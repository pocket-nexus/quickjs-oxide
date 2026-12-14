//! Lowering from the compiler's stack code to `quickjs-oxide-core`'s register code.
//!
//! The input is the [`UnlinkedFunction`] tree the front end compiles:
//! QuickJS-shaped stack code whose operand-stack depth is static at every
//! instruction. The stack depth is the register allocator. Register 0 is
//! `this`, then the parameters, then the locals, then one temporary `T(d)` per
//! stack depth `d`.
//!
//! The lowering walks the code with a symbolic stack. An entry is either
//! *canonical* (its value is in `T(d)` for its own depth `d`), a local or
//! parameter register that was pushed but not copied, or a constant that was
//! pushed but not loaded. Consumers read operands where they are. Two rules
//! keep that correct:
//!
//! 1. Before a jump, at a join point, and before a `Catch` or `Gosub`, every
//!    entry is made canonical, so every path into a join agrees on the layout.
//! 2. Before a write to a local register, every entry that still aliases that
//!    register is made canonical, so `x + (x = 2)` reads the old `x`.
//!
//! Bindings captured by an inner function live in cells (one-slot heap
//! objects): the binding's register holds the cell, a closure holds the cells
//! it captures, and `CloseLocal` replaces the frame's cell with a fresh copy,
//! as QuickJS's `close_loc` detaches a variable reference.

mod analysis;
#[cfg(test)]
mod ic_tests;
mod liveness;
mod perceus;
#[cfg(test)]
pub(crate) mod run_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod window_tests;

use oxide_core::{FxHashMap, FxHashSet};
use std::fmt;

use oxide_core::bytecode::builder::UnitLayout;
use oxide_core::bytecode::{
    Capture, CodeBuilder, CodeUnit, CodeUnitId, Handler, Opcode, REUSE_POOL_MASK, REUSE_TREE_FLAG,
    ValidateError, flags, perceus_call,
};
use oxide_core::vm::compile::Compiler;
use oxide_core::{
    HeapError, ObjectId, PackedSchemaDesc, PropertyKey, Runtime, StringId, Value as CoreValue,
};

use self::analysis::{Analysis, analyze_into};
use self::liveness::{
    CoalescedLocals, Liveness, LivenessScratch, compute_into as compute_liveness,
};
use self::perceus::{
    ArrayElemUpdate, LinearArrayOpKind, NestedFieldUpdate, PerceusCallSite, PerceusPlan,
    PerceusSource, ReuseArrayOpPlan, ReuseArrayWithPlan, ReuseCandidate, ReuseSpreadPlan,
    collect_perceus_diagnostics, plan_function, preview_borrow_args,
};
use crate::engine::code::bytecode::{
    ApplyKind, ArgumentsKind, DefineMethodKind, Instruction, IteratorCallKind, PrivateNameSource,
};
use crate::engine::code::function::UnlinkedFunction;
use crate::engine::code::function::metadata::{
    ClosureSource, ClosureVariableKind, ClosureVariableName, ConstructorKind, DeclaredOwnership,
    EvalKind, FunctionKind, PerceusFunctionReport, TsTypeHint,
};
use crate::engine::value::{JsString, PrimitiveValue};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LowerError {
    /// A construct the lowering does not support (direct eval code, or an
    /// instruction or constant it has no form for).
    Unsupported(String),
    /// A dropped feature that is an early `SyntaxError` (`with`).
    Syntax(String),
    /// The input broke an invariant the stack code guarantees.
    Internal(String),
    Heap(HeapError),
    /// The publication validator rejected a lowered unit.
    Invalid(ValidateError, Option<String>),
}

impl LowerError {
    fn unsupported(construct: impl Into<String>) -> LowerError {
        LowerError::Unsupported(construct.into())
    }
}

impl fmt::Display for LowerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LowerError::Unsupported(construct) => write!(f, "unsupported: {construct}"),
            LowerError::Syntax(message) => write!(f, "SyntaxError: {message}"),
            LowerError::Internal(message) => write!(f, "internal lowering error: {message}"),
            LowerError::Heap(error) => write!(f, "{error}"),
            LowerError::Invalid(error, Some(ctx)) => write!(f, "{error} ({ctx})"),
            LowerError::Invalid(error, None) => write!(f, "{error}"),
        }
    }
}

impl From<HeapError> for LowerError {
    fn from(error: HeapError) -> Self {
        LowerError::Heap(error)
    }
}

impl From<ValidateError> for LowerError {
    fn from(error: ValidateError) -> Self {
        LowerError::Invalid(error, None)
    }
}

/// A script lowered and instantiated on the core.
pub(crate) struct LoweredScript {
    pub(crate) root: CodeUnitId,
    /// The script's function object. Unrooted: the caller holds it before
    /// its next allocation.
    pub(crate) function: ObjectId,
    /// Perceus/PackedStruct diagnostics emitted when `--perceus-warn` or `--perceus-report` is active.
    pub(crate) diagnostics: Vec<String>,
    /// Structured per-function Perceus planning reports (`E1`).
    pub(crate) reports: Vec<PerceusFunctionReport>,
}

/// Lowers a compiled script and every function in it, publishes the units
/// children first, and instantiates the root.
pub(crate) fn lower_script(
    runtime: &mut Runtime,
    script: &UnlinkedFunction,
) -> Result<LoweredScript, LowerError> {
    lower_script_into(&mut runtime.compiler(), script)
}

/// [`lower_script`] into a runtime's [`Compiler`]: from the host before the
/// program runs, or from a native compiling `eval` code while it runs.
pub(crate) fn lower_script_into(
    runtime: &mut Compiler<'_>,
    script: &UnlinkedFunction,
) -> Result<LoweredScript, LowerError> {
    lower_script_with(runtime, script, TreeCache::default())
}

/// Lowers a script the caller no longer needs with explicit Perceus/PackedStruct lowering toggle:
/// each function's source text moves into its unit instead of being copied.
pub(crate) fn lower_owned_script_into_with_perceus(
    runtime: &mut Compiler<'_>,
    script: UnlinkedFunction,
    perceus: bool,
) -> Result<LoweredScript, LowerError> {
    lower_owned_script_into_with_diagnostics(runtime, script, perceus, false, false)
}

/// [`lower_owned_script_into`] with explicit Perceus toggle and diagnostic flags.
pub(crate) fn lower_owned_script_into_with_diagnostics(
    runtime: &mut Compiler<'_>,
    script: UnlinkedFunction,
    perceus: bool,
    emit_perceus_warn: bool,
    emit_perceus_report: bool,
) -> Result<LoweredScript, LowerError> {
    lower_owned_script_into_with_reports(
        runtime,
        script,
        perceus,
        emit_perceus_warn,
        emit_perceus_report,
        false,
        &[],
    )
}

/// [`lower_owned_script_into`] with explicit Perceus toggle, diagnostic flags,
/// structured report collection (`E1`), and declared function ownership contracts.
pub(crate) fn lower_owned_script_into_with_reports(
    runtime: &mut Compiler<'_>,
    mut script: UnlinkedFunction,
    perceus: bool,
    emit_perceus_warn: bool,
    emit_perceus_report: bool,
    collect_perceus_reports: bool,
    declared_ownership: &[(String, DeclaredOwnership)],
) -> Result<LoweredScript, LowerError> {
    let mut sources = Vec::new();
    script.take_sources(&mut sources);
    let tree = TreeCache {
        sources: Some(sources.into_iter()),
        disable_perceus: !perceus,
        emit_perceus_warn,
        emit_perceus_report,
        collect_perceus_reports: collect_perceus_reports || !declared_ownership.is_empty(),
        declared_ownership: declared_ownership.to_vec(),
        ..TreeCache::default()
    };
    lower_script_with(runtime, &script, tree)
}

#[cfg(feature = "f32")]
fn tree_uses_ts_f32(function: &UnlinkedFunction) -> bool {
    let meta = function.metadata();
    if matches!(
        meta.ts_return_hint,
        TsTypeHint::Float32 | TsTypeHint::Float32Array
    ) || meta
        .ts_param_hints
        .iter()
        .any(|&h| matches!(h, TsTypeHint::Float32 | TsTypeHint::Float32Array))
        || function
            .local_definitions()
            .iter()
            .any(|d| matches!(d.ts_hint, TsTypeHint::Float32 | TsTypeHint::Float32Array))
    {
        return true;
    }
    function
        .constants()
        .iter()
        .filter_map(|c| c.as_child())
        .any(tree_uses_ts_f32)
}

/// Scans a root script/module function for `const name = new Float32Array(...)`
/// single-write global/module bindings when the tree uses TypeScript `: f32` /
/// `: Float32Array` hints.
#[cfg(feature = "f32")]
fn collect_const_f32_array_globals(script: &UnlinkedFunction, out: &mut FxHashSet<JsString>) {
    let code = script.code();
    let closures = script.closure_variables();
    let constants = script.constants();
    let cv_name = |cv_idx: u16| -> Option<&JsString> {
        let cv = closures.get(usize::from(cv_idx))?;
        let ClosureVariableName::Constant(c) = cv.name else {
            return None;
        };
        let PrimitiveValue::String(s) = constants.get(c as usize)?.as_primitive()? else {
            return None;
        };
        Some(s)
    };
    for (pc, insn) in code.iter().enumerate() {
        let (Instruction::PutVarInit(dst_cv) | Instruction::InitializeVarRef(dst_cv)) = *insn
        else {
            continue;
        };
        let Some(dst_desc) = closures.get(usize::from(dst_cv)) else {
            continue;
        };
        if !dst_desc.is_const || pc < 3 {
            continue;
        }
        let Instruction::Construct(argc) = code[pc - 1] else {
            continue;
        };
        // Walk back briefly for `GetVar(ctor_cv); Dup` of `"Float32Array"`.
        let search_start = pc.saturating_sub(8 + usize::from(argc) * 4);
        for k in (search_start..pc - 1).rev() {
            if let Instruction::GetVar(ctor_cv) = code[k]
                && matches!(code.get(k + 1), Some(Instruction::Dup))
                && matches!(
                    closures.get(usize::from(ctor_cv)).map(|c| c.source),
                    Some(ClosureSource::Global | ClosureSource::ParentGlobal(_))
                )
                && cv_name(ctor_cv).is_some_and(|s| s.flat_latin1() == Some(b"Float32Array"))
                && let Some(arr_name) = cv_name(dst_cv)
            {
                out.insert(arr_name.clone());
                break;
            }
        }
    }
}

fn lower_script_with(
    runtime: &mut Compiler<'_>,
    script: &UnlinkedFunction,
    mut tree: TreeCache,
) -> Result<LoweredScript, LowerError> {
    #[cfg(feature = "f32")]
    if tree_uses_ts_f32(script) {
        tree.tree_has_ts_f32 = true;
        collect_const_f32_array_globals(script, &mut tree.ts_f32_array_globals);
    }
    // BigInt constants are heap records but not atoms, which the compilation
    // keeps: they stay on the root stack until `instantiate` attaches the
    // constant tables.
    let mark = runtime.heap_mut().roots().mark();
    let result = (|| {
        let mut constants = FxHashMap::default();
        let empty_borrows = FxHashMap::default();
        let root = lower_tree(
            runtime,
            &mut tree,
            script,
            None,
            None,
            None,
            (&empty_borrows, &empty_borrows),
            &mut constants,
        )?;
        let order = runtime.units().tree(root);
        let tables: Vec<&[CoreValue]> = order.iter().map(|id| constants[id].as_slice()).collect();
        let function = runtime.instantiate(root, &tables)?;
        Ok(LoweredScript {
            root,
            function,
            diagnostics: std::mem::take(&mut tree.perceus_diagnostics),
            reports: std::mem::take(&mut tree.perceus_reports),
        })
    })();
    runtime.heap_mut().roots().truncate(mark);
    result
}

/// Lowers a compiled module's function tree into `runtime` and describes
/// its bindings, requests, imports and exports for the core's module
/// records; also returns the root unit, any Perceus diagnostics, and structured reports (`E1`).
#[allow(clippy::type_complexity)]
pub(crate) fn lower_module_tree_into_with_reports(
    runtime: &mut Compiler<'_>,
    module: &crate::engine::code::module::UnlinkedModule,
    perceus: bool,
    emit_perceus_warn: bool,
    emit_perceus_report: bool,
    collect_perceus_reports: bool,
    declared_ownership: &[(String, DeclaredOwnership)],
) -> Result<
    (
        oxide_core::vm::module::ModuleSource,
        CodeUnitId,
        Vec<String>,
        Vec<PerceusFunctionReport>,
    ),
    LowerError,
> {
    use crate::engine::code::module::{
        ModuleExportTarget, ModuleImportName, ModuleLinkInitializerValue,
    };
    use oxide_core::vm::module as core;
    let mut module_link_functions = FxHashMap::default();
    if perceus {
        for initializer in module.link_initializers() {
            if let ModuleLinkInitializerValue::Function { constant, .. } = initializer.value {
                module_link_functions.insert(constant, initializer.closure_index);
            }
        }
    }
    let tree = TreeCache {
        disable_perceus: !perceus,
        module_link_functions,
        emit_perceus_warn,
        emit_perceus_report,
        collect_perceus_reports: collect_perceus_reports || !declared_ownership.is_empty(),
        declared_ownership: declared_ownership.to_vec(),
        ..TreeCache::default()
    };
    let lowered = lower_script_with(runtime, module.function(), tree)?;
    let function = module.function();
    let text = |string: &JsString| String::from_utf16_lossy(&string_units(string));
    let name = |name: &ModuleImportName| match name {
        ModuleImportName::Name(name) => Some(text(name)),
        ModuleImportName::Namespace => None,
    };
    let bindings = function
        .closure_variables()
        .iter()
        .map(|variable| match variable.source {
            ClosureSource::ModuleImport | ClosureSource::ModuleImportCollision => {
                core::ModuleBinding::Import
            }
            ClosureSource::ModuleImportMeta => core::ModuleBinding::ImportMeta,
            _ => core::ModuleBinding::Declaration {
                lexical: variable.is_lexical,
            },
        })
        .collect();
    let requests = module
        .requested_modules()
        .iter()
        .map(|request| core::ModuleRequest {
            specifier: text(&request.specifier),
            attributes: request
                .attributes
                .effective()
                .unwrap_or(&[])
                .iter()
                .map(|attribute| (text(&attribute.key), text(&attribute.value)))
                .collect(),
        })
        .collect();
    let imports = module
        .imports()
        .iter()
        .map(|import| core::ModuleImport {
            request: import.request.0,
            name: name(&import.import_name),
            binding: import.closure_index,
        })
        .collect();
    let exports = module
        .exports()
        .iter()
        .map(|export| core::ModuleExport {
            name: text(&export.export_name),
            target: match &export.target {
                ModuleExportTarget::Local { closure_index } => {
                    core::ExportTarget::Local(*closure_index)
                }
                ModuleExportTarget::Indirect {
                    request,
                    import_name,
                } => core::ExportTarget::Indirect {
                    request: request.0,
                    name: name(import_name),
                },
            },
        })
        .collect();
    let star_exports = module
        .star_exports()
        .iter()
        .map(|star| star.request.0)
        .collect();
    // A function constant's position among the root's children.
    let child_of = |constant: u32| {
        function.constants()[..constant as usize]
            .iter()
            .filter(|constant| constant.as_child().is_some())
            .count() as u32
    };
    let initializers = module
        .link_initializers()
        .iter()
        .map(|initializer| core::ModuleInitializer {
            binding: initializer.closure_index,
            function: match initializer.value {
                ModuleLinkInitializerValue::Undefined => None,
                ModuleLinkInitializerValue::Function {
                    constant,
                    inferred_name,
                } => Some((child_of(constant), inferred_name.is_some())),
            },
        })
        .collect();
    let source = core::ModuleSource::Compiled {
        function: lowered.function,
        tables: core::ModuleTables {
            bindings,
            requests,
            imports,
            exports,
            star_exports,
            initializers,
            has_top_level_await: module.has_top_level_await(),
        },
        import_meta: Vec::new(),
    };
    Ok((source, lowered.root, lowered.diagnostics, lowered.reports))
}

/// Whether a unit of the tree under `root` has an `import()` call.
#[cfg(feature = "test262-host")]
pub(crate) fn tree_has_import_call(units: oxide_core::Units<'_>, root: CodeUnitId) -> bool {
    units.tree(root).into_iter().any(|unit| {
        units
            .get(unit)
            .code
            .iter()
            .any(|insn| insn.op == oxide_core::bytecode::Opcode::ImportCall)
    })
}

/// The compare-jump instruction taken exactly when `test` is not, if there is one.
fn negated_jump(mut test: oxide_core::Insn) -> Option<oxide_core::Insn> {
    use Opcode::*;
    #[cfg(feature = "f32")]
    if test.op == JCmpF32 {
        test.c ^= oxide_core::bytecode::f32_cmp::ALL;
        return Some(test);
    }
    test.op = match test.op {
        JTrue => JFalse,
        JFalse => JTrue,
        JLt => JNlt,
        JNlt => JLt,
        JLte => JNlte,
        JNlte => JLte,
        JGt => JNgt,
        JNgt => JGt,
        JGte => JNgte,
        JNgte => JGte,
        JEq => JNeq,
        JNeq => JEq,
        JStrictEq => JStrictNeq,
        JStrictNeq => JStrictEq,
        JLtI => JNltI,
        JNltI => JLtI,
        JLteI => JNlteI,
        JNlteI => JLteI,
        JGtI => JNgtI,
        JNgtI => JGtI,
        JGteI => JNgteI,
        JNgteI => JGteI,
        JEqI => JNeqI,
        JNeqI => JEqI,
        JStrictEqI => JStrictNeqI,
        JStrictNeqI => JStrictEqI,
        _ => return None,
    };
    Some(test)
}

/// Lowers and publishes `function` after its children. `parent` is the
/// parent's layout (`None` for the script), which places the parent's locals
/// for this function's captures; `inferred` the name the parent's code gives
/// it where it creates it ([`inferred_names`]).
#[allow(clippy::too_many_arguments)]
fn lower_tree(
    runtime: &mut Compiler<'_>,
    tree: &mut TreeCache,
    function: &UnlinkedFunction,
    prepared: Option<(Analysis, Liveness, Layout)>,
    parent: Option<&Layout>,
    inferred: Option<&JsString>,
    parent_borrows: (&FxHashMap<u16, u8>, &FxHashMap<u16, u8>),
    constants: &mut FxHashMap<CodeUnitId, Vec<CoreValue>>,
) -> Result<CodeUnitId, LowerError> {
    let (analysis, liveness, layout) = match prepared {
        Some(triple) => triple,
        None => {
            let mut analysis = tree.analyses.pop().unwrap_or_default();
            analyze_into(function.code(), &mut analysis, &mut tree.analysis_scratch)?;
            let mut liveness = tree.livenesses.pop().unwrap_or_default();
            if !tree.disable_perceus {
                compute_liveness(
                    function,
                    &analysis,
                    &mut liveness,
                    &mut tree.liveness_scratch,
                );
            }
            let layout = Layout::of_with_liveness(function, &analysis, &liveness)?;
            (analysis, liveness, layout)
        }
    };
    let names = inferred_names(function, &analysis);
    let has_children = function
        .constants()
        .iter()
        .any(|constant| constant.as_child().is_some());

    let mut children = Vec::new();
    if has_children {
        let mut prepared_children = Vec::new();
        let mut child_preview_by_const = vec![0u8; function.constants().len()];
        for (index, constant) in function.constants().iter().enumerate() {
            if let Some(child) = constant.as_child() {
                let mut c_analysis = tree.analyses.pop().unwrap_or_default();
                analyze_into(child.code(), &mut c_analysis, &mut tree.analysis_scratch)?;
                let mut c_liveness = tree.livenesses.pop().unwrap_or_default();
                if !tree.disable_perceus {
                    compute_liveness(
                        child,
                        &c_analysis,
                        &mut c_liveness,
                        &mut tree.liveness_scratch,
                    );
                }
                let c_layout = Layout::of_with_liveness(child, &c_analysis, &c_liveness)?;
                let c_cap_args = if !tree.disable_perceus {
                    captured_bindings(child)?.0
                } else {
                    Vec::new()
                };
                prepared_children
                    .push((index, child, c_analysis, c_liveness, c_layout, c_cap_args));
            }
        }

        let mut my_closure_borrows: FxHashMap<u16, u8> = FxHashMap::default();
        let mut my_local_borrows: FxHashMap<u16, u8> = FxHashMap::default();
        if !tree.disable_perceus {
            // Propagate enclosing closure/local borrow masks into `function`'s closure slots.
            if !parent_borrows.0.is_empty() || !parent_borrows.1.is_empty() {
                for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
                    match cv.source {
                        ClosureSource::ParentClosure(p_cv) => {
                            if let Some(&m) = parent_borrows.0.get(&p_cv)
                                && m != 0
                            {
                                my_closure_borrows.insert(cv_idx as u16, m);
                            }
                        }
                        ClosureSource::ParentLocal(p_loc) => {
                            if let Some(&m) = parent_borrows.1.get(&p_loc)
                                && m != 0
                            {
                                my_closure_borrows.insert(cv_idx as u16, m);
                            }
                        }
                        _ => {}
                    }
                }
            }

            // Pre-index single-write `FClosure(c_idx) -> PutLocal/PutVar` bindings in `function`
            // so forward-declared and multi-hop sibling borrow callees converge in fixed-point passes.
            let mut fclosure_local_targets: Vec<(usize, u16)> = Vec::new();
            let mut fclosure_var_targets: Vec<(usize, u16)> = Vec::new();
            {
                let code = function.code();
                let metadata = function.metadata();
                let mut l_writes = vec![0u32; usize::from(metadata.local_count)];
                let mut v_writes = vec![0u32; usize::from(metadata.closure_count)];
                for insn in code {
                    match *insn {
                        Instruction::PutLocal(x)
                        | Instruction::InitializeLocal(x)
                        | Instruction::SetLocal(x)
                        | Instruction::PutLocalCheck(x)
                        | Instruction::SetLocalCheck(x) => {
                            if let Some(c) = l_writes.get_mut(usize::from(x)) {
                                *c += 1;
                            }
                        }
                        Instruction::PutVar(x)
                        | Instruction::PutVarInit(x)
                        | Instruction::PutVarRef(x)
                        | Instruction::InitializeVarRef(x)
                        | Instruction::SetVarRef(x)
                        | Instruction::PutVarRefCheck(x) => {
                            if let Some(c) = v_writes.get_mut(usize::from(x)) {
                                *c += 1;
                            }
                        }
                        _ => {}
                    }
                }
                let fusible = |at: usize| {
                    at < code.len() && analysis.depth[at].is_some() && !analysis.label[at]
                };
                for (pc, insn) in code.iter().enumerate() {
                    if analysis.depth[pc].is_none() {
                        continue;
                    }
                    if let Instruction::FClosure(c_idx) = *insn {
                        let next =
                            if fusible(pc + 1) && matches!(code[pc + 1], Instruction::SetName(_)) {
                                pc + 2
                            } else {
                                pc + 1
                            };
                        if fusible(next) {
                            match code[next] {
                                Instruction::PutLocal(l)
                                | Instruction::InitializeLocal(l)
                                | Instruction::PutLocalCheck(l) => {
                                    if l_writes.get(usize::from(l)).copied() == Some(1) {
                                        fclosure_local_targets.push((c_idx as usize, l));
                                    }
                                }
                                Instruction::PutVar(cv)
                                | Instruction::PutVarInit(cv)
                                | Instruction::PutVarRef(cv)
                                | Instruction::InitializeVarRef(cv)
                                | Instruction::PutVarRefCheck(cv) => {
                                    if v_writes.get(usize::from(cv)).copied() == Some(1) {
                                        fclosure_var_targets.push((c_idx as usize, cv));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            let is_top_module = parent.is_none() && function.metadata().is_module;
            for _pass in 0..4 {
                let mut changed = false;
                for (index, child, c_analysis, c_liveness, c_layout, c_cap_args) in
                    &prepared_children
                {
                    let c_inferred = names.get(*index).copied().flatten();
                    let c_name = child.func_name().filter(|n| !n.is_empty()).or(c_inferred);
                    let preview_mask = preview_borrow_args(
                        child,
                        c_inferred,
                        &tree.declared_ownership,
                        c_analysis,
                        c_liveness,
                        c_cap_args,
                        c_layout.temp_registers == u32::MAX,
                        &tree.perceus_borrow_names,
                        &my_closure_borrows,
                        &my_local_borrows,
                    );
                    if preview_mask != child_preview_by_const[*index] {
                        child_preview_by_const[*index] = preview_mask;
                        changed = true;
                        if preview_mask != 0 {
                            if let Some(fn_name) = c_name
                                && !fn_name.is_empty()
                            {
                                tree.perceus_borrow_names
                                    .insert(fn_name.clone(), preview_mask);
                            }
                            if is_top_module
                                && let Some(&closure_idx) =
                                    tree.module_link_functions.get(&(*index as u32))
                            {
                                my_closure_borrows.insert(closure_idx, preview_mask);
                            }
                            for &(fc_idx, l) in &fclosure_local_targets {
                                if fc_idx == *index {
                                    my_local_borrows.insert(l, preview_mask);
                                }
                            }
                            for &(fc_idx, cv) in &fclosure_var_targets {
                                if fc_idx == *index {
                                    my_closure_borrows.insert(cv, preview_mask);
                                }
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }

        for (index, child, c_analysis, c_liveness, c_layout, _) in prepared_children {
            let name = names.get(index).copied().flatten();
            children.push(lower_tree(
                runtime,
                tree,
                child,
                Some((c_analysis, c_liveness, c_layout)),
                Some(&layout),
                name,
                (&my_closure_borrows, &my_local_borrows),
                constants,
            )?);
        }
    }

    let named = names.iter().map(Option::is_some).collect();
    let (unit, pool) = lower_function_with_liveness(
        runtime,
        tree,
        function,
        analysis,
        liveness,
        layout,
        parent,
        children,
        inferred,
        named,
        parent_borrows,
    )?;
    let borrow_args = unit.borrow_args;
    let id = match runtime.publish(unit) {
        Ok(id) => id,
        Err(err) => {
            let fn_label = function
                .func_name()
                .or(inferred)
                .map_or_else(|| "<anon>".to_owned(), |s| s.to_utf8_lossy());
            return Err(LowerError::Invalid(err, Some(format!("fn {fn_label}"))));
        }
    };
    if borrow_args != 0
        && let Some(fn_name) = function.func_name().or(inferred)
        && !fn_name.is_empty()
    {
        tree.perceus_borrow_names
            .insert(fn_name.clone(), borrow_args);
    }
    constants.insert(id, pool);
    Ok(id)
}

/// The names `function`'s code gives its anonymous children where it creates
/// them, indexed by constant (empty when it creates none): a child without a name of its own whose every
/// `FClosure` is followed, at no join, by a `SetName` of a string constant or
/// a plain method's `DefineMethod`. Its unit carries the name, so a new
/// closure is named without `SetFunctionName` and its properties stay
/// pending.
fn inferred_names<'f>(
    function: &'f UnlinkedFunction,
    analysis: &Analysis,
) -> Vec<Option<&'f JsString>> {
    let code = function.code();
    let constants = function.constants();
    if !constants
        .iter()
        .any(|constant| constant.as_child().is_some())
    {
        return Vec::new();
    }
    let string = |index: u32| match constants.get(index as usize)?.as_primitive()? {
        PrimitiveValue::String(string) => Some(string),
        _ => None,
    };
    // Per constant: unseen, a name every `FClosure` so far agrees on, or
    // `Some(None)` once one does not.
    let mut names: Vec<Option<Option<&'f JsString>>> = vec![None; constants.len()];
    for (pc, instruction) in code.iter().enumerate() {
        let Instruction::FClosure(child) = *instruction else {
            continue;
        };
        let anonymous = constants
            .get(child as usize)
            .and_then(|constant| constant.as_child())
            .is_some_and(|child| child.func_name().is_none_or(|name| name.is_empty()));
        let name = match code.get(pc + 1) {
            _ if !anonymous || analysis.label.get(pc + 1).copied().unwrap_or(true) => None,
            Some(&Instruction::SetName(name)) => string(name),
            Some(&Instruction::DefineMethod {
                key,
                kind: DefineMethodKind::Method,
                ..
            }) => string(key),
            _ => None,
        };
        let Some(entry) = names.get_mut(child as usize) else {
            continue;
        };
        match entry {
            None => *entry = Some(name),
            Some(seen) if *seen != name => *seen = None,
            Some(_) => {}
        }
    }
    names.into_iter().map(Option::flatten).collect()
}

/// Lowers one function whose children are already published, given its
/// analysis and the layout that analysis gives it. `inferred` is the name its
/// parent gives it, `named` the children it gives one ([`inferred_names`]).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn lower_function(
    runtime: &mut Compiler<'_>,
    tree: &mut TreeCache,
    function: &UnlinkedFunction,
    analysis: Analysis,
    layout: Layout,
    parent: Option<&Layout>,
    children: Vec<CodeUnitId>,
    inferred: Option<&JsString>,
    named: Vec<bool>,
) -> Result<(CodeUnit, Vec<CoreValue>), LowerError> {
    let mut liveness = Liveness::default();
    compute_liveness(
        function,
        &analysis,
        &mut liveness,
        &mut tree.liveness_scratch,
    );
    let empty_borrows = FxHashMap::default();
    lower_function_with_liveness(
        runtime,
        tree,
        function,
        analysis,
        liveness,
        layout,
        parent,
        children,
        inferred,
        named,
        (&empty_borrows, &empty_borrows),
    )
}

#[allow(clippy::too_many_arguments)]
fn lower_function_with_liveness(
    runtime: &mut Compiler<'_>,
    tree: &mut TreeCache,
    function: &UnlinkedFunction,
    analysis: Analysis,
    liveness: Liveness,
    layout: Layout,
    parent: Option<&Layout>,
    children: Vec<CodeUnitId>,
    inferred: Option<&JsString>,
    named: Vec<bool>,
    parent_borrows: (&FxHashMap<u16, u8>, &FxHashMap<u16, u8>),
) -> Result<(CodeUnit, Vec<CoreValue>), LowerError> {
    check_surface(function)?;
    let is_script = parent.is_none() && !function.metadata().is_module;
    let child_borrow_args: Vec<u8> = children
        .iter()
        .map(|&cid| runtime.units().lookup(cid).map_or(0, |u| u.borrow_args))
        .collect();
    let mut lowerer = Lowerer::new(
        runtime,
        tree,
        function,
        analysis,
        liveness,
        layout,
        is_script,
        inferred,
        &child_borrow_args,
        parent_borrows,
    )?;
    lowerer.inferred_name = inferred.cloned();
    lowerer.named_children = named;
    if !lowerer.tree.disable_perceus
        && (lowerer.tree.emit_perceus_warn
            || lowerer.tree.emit_perceus_report
            || lowerer.tree.collect_perceus_reports
            || lowerer.perceus.declared_ownership != DeclaredOwnership::Inferred)
    {
        let report = collect_perceus_diagnostics(
            lowerer.function,
            inferred,
            parent.is_none(),
            &lowerer.analysis,
            &lowerer.liveness,
            &lowerer.captured_arguments,
            lowerer.layout.temp_registers == u32::MAX,
            &lowerer.perceus,
            lowerer.tree.emit_perceus_warn,
            lowerer.tree.emit_perceus_report,
            &mut lowerer.tree.perceus_diagnostics,
        );
        lowerer.tree.perceus_reports.push(report);
    }
    lowerer.prologue()?;
    lowerer.body()?;
    lowerer.finish(parent, children)
}

/// What the lowering of one tree keeps from one function to the next.
#[derive(Default)]
struct TreeCache {
    /// The key and the atom of each string of the tree, by its address; the
    /// string is kept, so the address is not reused while the entry is.
    keys: FxHashMap<usize, (JsString, PropertyKey)>,
    atoms: FxHashMap<usize, (JsString, StringId)>,
    /// The tree's file name, converted once.
    filename: Option<(JsString, std::rc::Rc<str>)>,
    /// Buffers kept for the next function: analyses not in use (a parent's
    /// stays in use while its children lower) and the lowering's own; one
    /// function lowers at a time.
    analyses: Vec<Analysis>,
    analysis_scratch: analysis::Scratch,
    livenesses: Vec<Liveness>,
    liveness_scratch: LivenessScratch,
    lowering: LowerScratch,
    perceus_borrow_names: FxHashMap<JsString, u8>,
    module_link_functions: FxHashMap<u32, u16>,
    /// Each function's source text moved out of an owned tree, in the order
    /// the functions lower (children first); `None` copies it from the tree.
    sources: Option<std::vec::IntoIter<Option<Box<[u8]>>>>,
    /// When `true`, skips Perceus/SROA/PackedStruct planning and emits pure-GC bytecode.
    disable_perceus: bool,
    emit_perceus_warn: bool,
    emit_perceus_report: bool,
    collect_perceus_reports: bool,
    declared_ownership: Vec<(String, DeclaredOwnership)>,
    perceus_diagnostics: Vec<String>,
    perceus_reports: Vec<PerceusFunctionReport>,
    /// True when any function in this tree carries TypeScript `: f32` / `: Float32Array` hints.
    tree_has_ts_f32: bool,
    /// Top-level `const` bindings initialized with `new Float32Array(...)` in an `f32`-annotated TS script.
    ts_f32_array_globals: FxHashSet<JsString>,
}

/// A [`Lowerer`]'s buffers between functions, empty.
#[derive(Default)]
struct LowerScratch {
    labels: Vec<Option<u32>>,
    fixups: Vec<(u32, usize)>,
    origins: Vec<usize>,
    stack: Vec<Entry>,
    name_keys: Vec<Option<PropertyKey>>,
    local_keys: Vec<Option<PropertyKey>>,
}

/// Where a function's locals and temporaries live. The window of 256
/// registers holds `this`, the parameters, the locals and the temporaries in
/// that order. A function whose locals do not all fit keeps the ones past
/// `window_locals` in the slots of a spill scope, held in the register after
/// the window's locals; its temporaries stay above every local, so a call's
/// window never covers one.
///
/// A function whose operand stack does not fit either keeps its first
/// `temp_registers` depths in registers and the deeper ones in the spill
/// scope's slots after the spilled locals, reached through [`SCRATCH`]
/// registers above the temporaries.
#[derive(Clone, Debug)]
struct Layout {
    first_local: u32,
    window_locals: u32,
    spill: Option<(u32, u32)>,
    temp_base: u32,
    /// The depths whose temporaries are registers: all of them (`u32::MAX`)
    /// unless the operand stack passes the window.
    temp_registers: u32,
    /// The spill slot of depth `temp_registers`.
    first_temp_slot: u32,
    /// The register a construction writes `new.target` into: a hidden local right after the parameters.
    new_target: Option<u32>,
    coalesced: CoalescedLocals,
}

/// Whether a function reads `new.target`: the prologue's pseudo binding, a
/// class constructor's check, or a derived constructor's implicit `super`.
fn uses_new_target(function: &UnlinkedFunction) -> bool {
    function.code().iter().any(|instruction| {
        matches!(
            instruction,
            Instruction::PushNewTarget
                | Instruction::CheckCtor
                | Instruction::InitDerivedConstructor
        )
    })
}

/// Local registers past the window are named from here: `SPILLED + slot`.
const SPILLED: u32 = 1 << 20;

/// The registers above the temporaries of a function whose operand stack
/// passes the window: the first carries a value between a slot and a
/// constant or another slot, the others hold the operands and results of
/// the instruction being built, taken in turn.
const SCRATCH: u32 = 8;

fn captured_bindings(function: &UnlinkedFunction) -> Result<(Vec<bool>, Vec<bool>), LowerError> {
    let metadata = function.metadata();
    let mut captured_arguments = vec![false; usize::from(metadata.argument_count)];
    let mut captured_locals = vec![false; usize::from(metadata.local_count)];
    for constant in function.constants() {
        let Some(child) = constant.as_child() else {
            continue;
        };
        for variable in child.closure_variables() {
            let slot = match variable.source {
                ClosureSource::ParentLocal(local) => captured_locals.get_mut(local as usize),
                ClosureSource::ParentArgument(argument) => {
                    captured_arguments.get_mut(argument as usize)
                }
                _ => continue,
            };
            *slot.ok_or_else(|| LowerError::Internal("capture out of range".into()))? = true;
        }
    }
    if function
        .code()
        .iter()
        .any(|instruction| matches!(instruction, Instruction::Arguments(ArgumentsKind::Mapped)))
    {
        captured_arguments.fill(true);
    }
    Ok((captured_arguments, captured_locals))
}

impl Layout {
    #[cfg(test)]
    fn of(function: &UnlinkedFunction, analysis: &Analysis) -> Result<Layout, LowerError> {
        let mut liveness = Liveness::default();
        compute_liveness(
            function,
            analysis,
            &mut liveness,
            &mut LivenessScratch::default(),
        );
        Self::of_with_liveness(function, analysis, &liveness)
    }

    fn of_with_liveness(
        function: &UnlinkedFunction,
        analysis: &Analysis,
        liveness: &Liveness,
    ) -> Result<Layout, LowerError> {
        let (_, captured_locals) = captured_bindings(function)?;
        let coalesced = liveness.coalesce_locals(function, &captured_locals);
        let metadata = function.metadata();
        let new_target = uses_new_target(function).then(|| 1 + u32::from(metadata.argument_count));
        let first_local = 1 + u32::from(metadata.argument_count) + u32::from(new_target.is_some());
        let locals = u32::from(coalesced.physical_count);
        // One temporary above the deepest stack for scratch values.
        let temps = analysis.max_depth + 1;
        let window = oxide_core::bytecode::WINDOW;
        let stress = cfg!(feature = "register-stress");
        if !stress && first_local + locals + temps <= window {
            return Ok(Layout {
                first_local,
                window_locals: locals,
                spill: None,
                temp_base: first_local + locals,
                temp_registers: u32::MAX,
                first_temp_slot: 0,
                new_target,
                coalesced,
            });
        }
        if let Some(window_locals) = window
            .checked_sub(first_local + 1 + temps)
            .filter(|_| !stress)
        {
            let spill = first_local + window_locals;
            return Ok(Layout {
                first_local,
                window_locals,
                spill: Some((spill, locals - window_locals)),
                temp_base: spill + 1,
                temp_registers: u32::MAX,
                first_temp_slot: 0,
                new_target,
                coalesced,
            });
        }
        // The operand stack passes the window: a quarter of it at most for
        // locals, the spill register and the scratch registers at the top,
        // the temporaries that fit in between.
        let available = window
            .checked_sub(first_local + 1 + SCRATCH)
            .ok_or_else(|| LowerError::unsupported("functions with more than 256 registers"))?;
        let window_locals = locals.min(window / 4).min(available);
        let mut temp_registers = available - window_locals;
        if stress {
            temp_registers = temp_registers.min(2);
        }
        let spilled_locals = locals - window_locals;
        let spill = first_local + window_locals;
        Ok(Layout {
            first_local,
            window_locals,
            spill: Some((spill, spilled_locals + temps.saturating_sub(temp_registers))),
            temp_base: spill + 1,
            temp_registers,
            first_temp_slot: spilled_locals,
            new_target,
            coalesced,
        })
    }

    fn physical_local(&self, slot: u16) -> u32 {
        let slot = u32::from(slot);
        if slot < self.window_locals {
            self.first_local + slot
        } else {
            SPILLED + slot - self.window_locals
        }
    }

    fn local(&self, local: u16) -> u32 {
        let slot = self.coalesced.slot_of[usize::from(local)];
        self.physical_local(slot)
    }
}

/// Rejects whole-function features outside the surface.
fn check_surface(function: &UnlinkedFunction) -> Result<(), LowerError> {
    // `with` is a dropped feature: an early `SyntaxError`, as in strict code.
    if function
        .local_definitions()
        .iter()
        .any(|local| local.kind == ClosureVariableKind::WithObject)
    {
        return Err(LowerError::Syntax(
            "with statements are not supported".into(),
        ));
    }
    let metadata = function.metadata();
    let unsupported = if metadata.eval_kind == EvalKind::Direct {
        // Direct eval code: a direct `eval` runs as indirect eval (a dropped
        // feature), so only indirect eval code is compiled.
        Some("direct eval code")
    } else {
        None
    };
    unsupported.map_or(Ok(()), |construct| Err(LowerError::unsupported(construct)))
}

/// A symbolic operand-stack entry.
#[cfg_attr(not(feature = "f32"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
enum Entry {
    /// In `T(d)` for the entry's own depth `d`.
    Canon,
    /// Unboxed `f32` bit pattern in `T(d)` for the entry's own depth `d`.
    CanonF32,
    /// Still in this local, parameter or `this` register.
    Reg(u32),
    /// Unboxed `f32` bit pattern in this local or parameter register (`< 256`).
    F32Reg(u32),
    /// Compile-time `f32` literal bit pattern (`f.to_bits() as i32`).
    F32Const(i32),
    Int(i32),
    Undefined,
    Null,
    Bool(bool),
    /// A constant-pool index.
    Const(u32),
    /// A `Catch` marker; it has no register value.
    Marker,
}

/// Stack-code comparisons, for fusion with a following branch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Compare {
    Lt,
    Lte,
    Gt,
    Gte,
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
}

impl Compare {
    fn of(instruction: &Instruction) -> Option<Compare> {
        Some(match instruction {
            Instruction::Lt => Compare::Lt,
            Instruction::Lte => Compare::Lte,
            Instruction::Gt => Compare::Gt,
            Instruction::Gte => Compare::Gte,
            Instruction::Eq => Compare::Eq,
            Instruction::Neq => Compare::Neq,
            Instruction::StrictEq => Compare::StrictEq,
            Instruction::StrictNeq => Compare::StrictNeq,
            _ => return None,
        })
    }

    /// The comparison with its operands exchanged: `k < x` is `x > k`.
    fn mirrored(self) -> Compare {
        match self {
            Compare::Lt => Compare::Gt,
            Compare::Lte => Compare::Gte,
            Compare::Gt => Compare::Lt,
            Compare::Gte => Compare::Lte,
            symmetric => symmetric,
        }
    }

    /// The compare-jump taken when the comparison is `taken_when`. A negated
    /// relational form is `JN…`, not the opposite relation, because of NaN.
    fn jump(self, taken_when: bool, immediate: bool) -> Opcode {
        use Opcode as O;
        let (register, short) = match (self, taken_when) {
            (Compare::Lt, true) => (O::JLt, O::JLtI),
            (Compare::Lte, true) => (O::JLte, O::JLteI),
            (Compare::Gt, true) => (O::JGt, O::JGtI),
            (Compare::Gte, true) => (O::JGte, O::JGteI),
            (Compare::Lt, false) => (O::JNlt, O::JNltI),
            (Compare::Lte, false) => (O::JNlte, O::JNlteI),
            (Compare::Gt, false) => (O::JNgt, O::JNgtI),
            (Compare::Gte, false) => (O::JNgte, O::JNgteI),
            (Compare::Eq, true) | (Compare::Neq, false) => (O::JEq, O::JEqI),
            (Compare::Neq, true) | (Compare::Eq, false) => (O::JNeq, O::JNeqI),
            (Compare::StrictEq, true) | (Compare::StrictNeq, false) => {
                (O::JStrictEq, O::JStrictEqI)
            }
            (Compare::StrictNeq, true) | (Compare::StrictEq, false) => {
                (O::JStrictNeq, O::JStrictNeqI)
            }
        };
        if immediate { short } else { register }
    }

    fn value(self) -> Opcode {
        match self {
            Compare::Lt => Opcode::Lt,
            Compare::Lte => Opcode::Lte,
            Compare::Gt => Opcode::Gt,
            Compare::Gte => Opcode::Gte,
            Compare::Eq => Opcode::Eq,
            Compare::Neq => Opcode::Neq,
            Compare::StrictEq => Opcode::StrictEq,
            Compare::StrictNeq => Opcode::StrictNeq,
        }
    }

    #[cfg(feature = "f32")]
    fn mask_f32(self) -> u8 {
        use oxide_core::bytecode::f32_cmp;
        match self {
            Compare::Lt => f32_cmp::LT,
            Compare::Lte => f32_cmp::LTE,
            Compare::Gt => f32_cmp::GT,
            Compare::Gte => f32_cmp::GTE,
            Compare::Eq | Compare::StrictEq => f32_cmp::EQ,
            Compare::Neq | Compare::StrictNeq => f32_cmp::NEQ,
        }
    }

    #[cfg(feature = "f32")]
    fn jump_mask_f32(self, taken_when: bool) -> u8 {
        let m = self.mask_f32();
        if taken_when {
            m
        } else {
            m ^ oxide_core::bytecode::f32_cmp::ALL
        }
    }
}

fn unary(instruction: &Instruction) -> Option<Opcode> {
    Some(match instruction {
        Instruction::Neg => Opcode::Neg,
        Instruction::Plus => Opcode::Plus,
        Instruction::Inc => Opcode::Inc,
        Instruction::Dec => Opcode::Dec,
        Instruction::BitNot => Opcode::BitNot,
        Instruction::Not => Opcode::Not,
        Instruction::TypeOf => Opcode::TypeOf,
        Instruction::ToPropKey => Opcode::ToPropertyKey,
        Instruction::IsUndefinedOrNull => Opcode::IsUndefinedOrNull,
        _ => return None,
    })
}

/// A binary operator and its `i32`-immediate form, if it has one.
fn binary(instruction: &Instruction) -> Option<(Opcode, Option<Opcode>)> {
    Some(match instruction {
        Instruction::Add => (Opcode::Add, Some(Opcode::AddI)),
        Instruction::Sub => (Opcode::Sub, Some(Opcode::SubI)),
        Instruction::Mul => (Opcode::Mul, Some(Opcode::MulI)),
        Instruction::Div => (Opcode::Div, None),
        Instruction::Mod => (Opcode::Mod, None),
        Instruction::Pow => (Opcode::Pow, None),
        Instruction::Shl => (Opcode::Shl, Some(Opcode::ShlI)),
        Instruction::Sar => (Opcode::Sar, Some(Opcode::SarI)),
        Instruction::Shr => (Opcode::Shr, Some(Opcode::ShrI)),
        Instruction::BitAnd => (Opcode::BitAnd, Some(Opcode::BitAndI)),
        Instruction::BitOr => (Opcode::BitOr, Some(Opcode::BitOrI)),
        Instruction::BitXor => (Opcode::BitXor, Some(Opcode::BitXorI)),
        Instruction::InstanceOf => (Opcode::InstanceOf, None),
        Instruction::In => (Opcode::In, None),
        _ => return None,
    })
}

/// What an instruction outside the surface belongs to, for `Unsupported`:
/// the construct when it is a named one, else the stack-code name.
fn unsupported_instruction(instruction: &Instruction) -> LowerError {
    use Instruction as I;
    let construct = match instruction {
        I::CheckCtor
        | I::DefineClass { .. }
        | I::InstallClassInstanceInitializer
        | I::CallClassInstanceInitializer
        | I::RunClassStaticInitializer
        | I::CallClassStaticBlock
        | I::PushHomeObject
        | I::GetSuper
        | I::GetSuperValue
        | I::GetSuperValueForCall
        | I::PutSuperValue => "classes",
        I::CopyDataProperties | I::CopyDataPropertiesExcluded { .. } => "object spread",
        I::ForInStart | I::ForInNext => "for-in",
        I::Import => "modules",
        _ => {
            let text = format!("{instruction:?}");
            let end = text.find(['(', ' ', '{']).unwrap_or(text.len());
            return LowerError::Unsupported(text[..end].to_owned());
        }
    };
    LowerError::unsupported(construct)
}

/// The `DefineMethod` flags of a stack-code method definition.
fn method_flags(kind: DefineMethodKind, enumerable: bool) -> u32 {
    use oxide_core::bytecode::opcode::method;
    let kind = match kind {
        DefineMethodKind::Method => 0,
        DefineMethodKind::Getter => method::GETTER,
        DefineMethodKind::Setter => method::SETTER,
    };
    kind | if enumerable { method::ENUMERABLE } else { 0 }
}

/// Whether QuickJS's `JS_NewAtom` makes `string` a tagged integer atom: the
/// canonical decimal spelling of an integer up to `JS_ATOM_MAX_INT`.
fn is_tagged_int_atom(string: &JsString) -> bool {
    let len = string.len();
    if len == 0 || len > 10 {
        return false;
    }
    let mut value: u64 = 0;
    for (index, unit) in string.utf16_units().enumerate() {
        let Some(digit) = unit
            .checked_sub(u16::from(b'0'))
            .filter(|digit| *digit <= 9)
        else {
            return false;
        };
        if index == 0 && digit == 0 && len > 1 {
            return false;
        }
        value = value * 10 + u64::from(digit);
    }
    value <= i32::MAX as u64
}

fn string_units(string: &JsString) -> Vec<u16> {
    string.utf16_units().collect()
}

/// The most operands one `ConcatN` joins.
const CONCAT_OPERANDS: usize = 16;

/// Marks a capture index in the set of bindings a check has proven
/// initialized since the last join point (a binding leaves the TDZ only
/// forward, and only `SetLocalUninitialized` re-enters it).
const CAPTURE_BIT: u32 = 1 << 31;

/// No pool slot or child ordinal yet.
const NO_SLOT: u32 = u32::MAX;

struct Lowerer<'a, 'c> {
    runtime: &'a mut Compiler<'c>,
    tree: &'a mut TreeCache,
    function: &'a UnlinkedFunction,
    code: &'a [Instruction],
    analysis: Analysis,
    is_script: bool,
    builder: CodeBuilder,
    stack: Vec<Entry>,
    temp_base: u32,
    layout: Layout,
    captured_arguments: Vec<bool>,
    captured_locals: Vec<bool>,
    /// Register PC of each stack PC that starts a label.
    labels: Vec<Option<u32>>,
    /// Jumps to patch: register PC, stack target.
    fixups: Vec<(u32, usize)>,
    /// The stack PC each register instruction came from.
    origins: Vec<usize>,
    pc: usize,
    /// The last instruction, if it only wrote a temporary: its PC and the
    /// temporary, for retargeting into a local.
    last_dest: Option<(u32, u32)>,
    /// Whether `last_dest`'s temporary previously held `(borrowed_temps, param_borrowed_temps)`
    /// before `push_result` overwrote it; retargeting `last_dest` to a different register
    /// uncovers that prior borrow in the temporary.
    last_dest_uncovered_borrow: (bool, bool),
    checked: FxHashSet<u32>,
    literal_field_slots: FxHashMap<usize, u32>,
    literal_finishes: FxHashMap<usize, u32>,
    /// Depth of temporaries used above the stack (TDZ checks of captures).
    max_scratch: u32,
    pool: Vec<CoreValue>,
    /// The pool slot of each constant, [`NO_SLOT`] until it is used.
    pool_index: Vec<u32>,
    /// The key of each string constant used as a name, and of each
    /// local's name.
    name_keys: Vec<Option<PropertyKey>>,
    local_keys: Vec<Option<PropertyKey>>,
    /// The ordinal of each child constant among the children, else [`NO_SLOT`].
    child_ordinal: Vec<u32>,
    this_keys: FxHashSet<u32>,
    /// Register PCs of the calls written as a direct `eval` (for the
    /// backtrace, which QuickJS gives no native frame there).
    direct_eval_sites: Vec<u32>,
    /// The next of the turn-taking scratch registers (see [`SCRATCH`]).
    next_scratch: u32,
    /// The scratch register the last [`Self::result_register`] gave for a
    /// depth in the spill scope.
    result_scratch: u8,
    /// Jumps that write a register on the way to a stack PC whose depth is
    /// in the spill scope, each through a stub after the code that stores
    /// it: the jump's register PC, the register and its temporary, the
    /// target.
    store_stubs: Vec<(u32, u8, u32, usize)>,
    /// The name the parent's code gives this function, for its unit when it
    /// has none of its own.
    inferred_name: Option<JsString>,
    /// The children whose units carry the name the `SetName` after their
    /// `FClosure` gives: that `SetName` emits nothing.
    named_children: Vec<bool>,
    liveness: Liveness,
    perceus: PerceusPlan,
    /// Temporary registers currently holding a `MaybeUnique` (`rc == 1`) value.
    unique_temps: FxHashSet<u32>,
    /// Temporary registers currently holding a `BorrowedLocal` / `BorrowedTree` value.
    borrowed_temps: FxHashSet<u32>,
    /// Temporary registers copied via `BorrowReg` from a `BorrowedParam` (`1..=8`).
    param_borrowed_temps: FxHashSet<u32>,
    /// Incoming `borrowed_temps` propagated along jumps targeting a stack `pc`.
    label_borrowed_temps: FxHashMap<usize, FxHashSet<u32>>,
    /// Incoming `param_borrowed_temps` propagated along jumps targeting a stack `pc`.
    label_param_borrowed_temps: FxHashMap<usize, FxHashSet<u32>>,
    /// Global `ts_schemas` indices referenced by this unit's `NewPackedStruct` /
    /// `ReusePackedStruct` instructions, deduplicated into compact per-unit indices.
    packed_schemas_used: Vec<u16>,
    /// True when TypeScript `: f32` / `: Float32Array` specialization is active for this unit.
    has_ts_f32: bool,
    /// Physical registers (`0..256`) holding unboxed `f32` bit patterns.
    f32_regs: [u64; 4],
    /// Physical registers (`0..256`) statically typed `: Float32Array`.
    f32_array_regs: [u64; 4],
    /// Physical registers (`0..256`) statically typed `: number` or `: f32`.
    numeric_hint_regs: [u64; 4],
    /// Closure variable indices statically known to hold a `const` `Float32Array`.
    f32_array_closures: FxHashSet<u16>,
    /// Stack depths `0..64` whose `Entry::Canon` temporary holds a `Float32Array`.
    f32_array_depths: u64,
}

impl<'a, 'c> Lowerer<'a, 'c> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        runtime: &'a mut Compiler<'c>,
        tree: &'a mut TreeCache,
        function: &'a UnlinkedFunction,
        analysis: Analysis,
        liveness: Liveness,
        layout: Layout,
        is_script: bool,
        inferred: Option<&JsString>,
        child_borrow_args: &[u8],
        parent_borrows: (&FxHashMap<u16, u8>, &FxHashMap<u16, u8>),
    ) -> Result<Self, LowerError> {
        let (captured_arguments, captured_locals) = captured_bindings(function)?;
        let mut child_ordinal = vec![NO_SLOT; function.constants().len()];
        let mut children = 0;
        for (index, constant) in function.constants().iter().enumerate() {
            let Some(_child) = constant.as_child() else {
                continue;
            };
            child_ordinal[index] = children;
            children += 1;
        }
        let code = function.code();
        let scratch = &mut tree.lowering;
        let mut labels = std::mem::take(&mut scratch.labels);
        labels.resize(code.len(), None);
        let mut name_keys = std::mem::take(&mut scratch.name_keys);
        name_keys.resize(function.constants().len(), None);
        let mut local_keys = std::mem::take(&mut scratch.local_keys);
        local_keys.resize(function.local_definitions().len(), None);
        let fixups = std::mem::take(&mut scratch.fixups);
        let origins = std::mem::take(&mut scratch.origins);
        let stack = std::mem::take(&mut scratch.stack);
        debug_assert!(fixups.is_empty() && origins.is_empty() && stack.is_empty());
        let perceus = if tree.disable_perceus {
            PerceusPlan::default()
        } else {
            plan_function(
                function,
                inferred,
                &tree.declared_ownership,
                &analysis,
                &liveness,
                &captured_locals,
                &captured_arguments,
                layout.window_locals,
                layout.temp_base,
                layout.temp_registers == u32::MAX,
                &layout.coalesced.slot_of,
                child_borrow_args,
                &tree.perceus_borrow_names,
                parent_borrows.0,
                parent_borrows.1,
            )
        };
        let extra_callee_saved = if layout.temp_registers == u32::MAX {
            perceus.sroa_reg_count + perceus.reuse_park_reg_count + perceus.packed_park_reg_count
        } else {
            0
        };
        let temp_base = layout.temp_base + extra_callee_saved;

        let mut has_ts_f32 = false;
        let mut f32_regs = [0u64; 4];
        let mut f32_array_regs = [0u64; 4];
        let mut numeric_hint_regs = [0u64; 4];
        let mut f32_array_closures = FxHashSet::default();
        if tree.tree_has_ts_f32 && layout.temp_registers == u32::MAX {
            let set_reg = |bits: &mut [u64; 4], r: u32| {
                if r < 256 {
                    bits[(r / 64) as usize] |= 1u64 << (r % 64);
                }
            };
            let metadata = function.metadata();
            let constants = function.constants();
            for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
                if matches!(
                    cv.source,
                    ClosureSource::Global | ClosureSource::ParentGlobal(_)
                ) && let ClosureVariableName::Constant(c) = cv.name
                    && let Some(PrimitiveValue::String(s)) =
                        constants.get(c as usize).and_then(|k| k.as_primitive())
                    && tree.ts_f32_array_globals.contains(s)
                {
                    f32_array_closures.insert(cv_idx as u16);
                }
            }
            let has_args_obj = code
                .iter()
                .any(|i| matches!(i, Instruction::Arguments(_) | Instruction::Rest(_)));
            if function.parameter_environment().is_none() && !has_args_obj {
                let param_bound = usize::from(metadata.argument_count).min(8);
                for k in 0..param_bound {
                    if captured_arguments.get(k).copied().unwrap_or(true) {
                        continue;
                    }
                    let r = 1 + k as u32;
                    match metadata.ts_param_hints[k] {
                        TsTypeHint::Float32 => {
                            set_reg(&mut f32_regs, r);
                            set_reg(&mut numeric_hint_regs, r);
                            has_ts_f32 = true;
                        }
                        TsTypeHint::Number => set_reg(&mut numeric_hint_regs, r),
                        TsTypeHint::Float32Array => {
                            set_reg(&mut f32_array_regs, r);
                            has_ts_f32 = true;
                        }
                        _ => {}
                    }
                }
            }
            for slot in 0..layout.coalesced.physical_count {
                let r = layout.physical_local(slot);
                let (cap, _, is_f32, _) = layout.coalesced.slots[slot as usize];
                if !cap && r < 256 && is_f32 {
                    set_reg(&mut f32_regs, r);
                    set_reg(&mut numeric_hint_regs, r);
                    has_ts_f32 = true;
                }
            }
            for (local_idx, def) in function.local_definitions().iter().enumerate() {
                if captured_locals.get(local_idx).copied().unwrap_or(true) {
                    continue;
                }
                let r = layout.local(local_idx as u16);
                if r >= 256 {
                    continue;
                }
                match def.ts_hint {
                    TsTypeHint::Number => set_reg(&mut numeric_hint_regs, r),
                    TsTypeHint::Float32Array => {
                        set_reg(&mut f32_array_regs, r);
                        has_ts_f32 = true;
                    }
                    _ => {}
                }
            }
            if !f32_array_closures.is_empty()
                || matches!(
                    metadata.ts_return_hint,
                    TsTypeHint::Float32 | TsTypeHint::Float32Array
                )
            {
                has_ts_f32 = true;
            }
        }

        Ok(Lowerer {
            runtime,
            tree,
            function,
            code,
            is_script,
            builder: CodeBuilder::with_capacity(function.code().len()),
            stack,
            temp_base,
            layout,
            captured_arguments,
            captured_locals,
            labels,
            fixups,
            origins,
            direct_eval_sites: Vec::new(),
            next_scratch: 0,
            result_scratch: 0,
            store_stubs: Vec::new(),
            inferred_name: None,
            named_children: Vec::new(),
            pc: 0,
            last_dest: None,
            last_dest_uncovered_borrow: (false, false),
            checked: FxHashSet::default(),
            literal_field_slots: FxHashMap::default(),
            literal_finishes: FxHashMap::default(),
            max_scratch: 0,
            pool: Vec::new(),
            pool_index: vec![NO_SLOT; function.constants().len()],
            name_keys,
            local_keys,
            child_ordinal,
            this_keys: FxHashSet::default(),
            analysis,
            liveness,
            perceus,
            unique_temps: FxHashSet::default(),
            borrowed_temps: FxHashSet::default(),
            param_borrowed_temps: FxHashSet::default(),
            label_borrowed_temps: FxHashMap::default(),
            label_param_borrowed_temps: FxHashMap::default(),
            packed_schemas_used: Vec::new(),
            has_ts_f32,
            f32_regs,
            f32_array_regs,
            numeric_hint_regs,
            f32_array_closures,
            f32_array_depths: 0,
        })
    }

    // ---- registers ----

    /// Base register of callee-saved `ReuseObjectLit` / `ReuseSpreadLit` parking slots
    /// (strictly below `self.temp_base` so calls never clobber them).
    fn reuse_park_base(&self) -> u32 {
        self.layout.temp_base + self.perceus.sroa_reg_count
    }

    /// Base register of callee-saved `NewPackedStruct` parking slots
    /// (strictly below `self.temp_base` so calls never clobber them).
    fn packed_park_base(&self) -> u32 {
        self.layout.temp_base + self.perceus.sroa_reg_count + self.perceus.reuse_park_reg_count
    }

    /// The temporary of `depth`: a register, or past the window's
    /// temporaries a slot of the spill scope, named as a spilled local is.
    fn temp(&self, depth: usize) -> u32 {
        let depth = depth as u32;
        if depth < self.layout.temp_registers {
            self.temp_base + depth
        } else {
            SPILLED + self.layout.first_temp_slot + depth - self.layout.temp_registers
        }
    }

    /// Whether the temporary of `depth` is a spill slot.
    fn spilled(&self, depth: usize) -> bool {
        depth as u32 >= self.layout.temp_registers
    }

    /// The scratch register that carries a value between a slot and a
    /// constant or another slot within one helper.
    fn transfer(&self) -> Result<u8, LowerError> {
        Self::r8(self.temp_base + self.layout.temp_registers)
    }

    /// The next turn-taking scratch register.
    fn rotating(&mut self) -> Result<u8, LowerError> {
        let index = 1 + self.next_scratch % (SCRATCH - 1);
        self.next_scratch = index;
        Self::r8(self.temp_base + self.layout.temp_registers + index)
    }

    /// `count` consecutive turn-taking scratch registers.
    fn scratch_run(&mut self, count: usize) -> Result<u8, LowerError> {
        let count = count as u32;
        if count >= SCRATCH {
            return Err(LowerError::Internal("a scratch run past the pool".into()));
        }
        let mut start = self.next_scratch % (SCRATCH - 1);
        if start + count > SCRATCH - 1 {
            start = 0;
        }
        self.next_scratch = start + count;
        Self::r8(self.temp_base + self.layout.temp_registers + 1 + start)
    }

    fn argument_register(&self, argument: u16) -> u32 {
        1 + u32::from(argument)
    }

    fn local_register(&self, local: u16) -> u32 {
        self.layout.local(local)
    }

    /// Maps a global `ts_schemas` index into this unit's compact local `packed_schemas` table.
    fn local_packed_schema(&mut self, global_idx: u16) -> u16 {
        if let Some(pos) = self
            .packed_schemas_used
            .iter()
            .position(|&g| g == global_idx)
        {
            return pos as u16;
        }
        let pos = self.packed_schemas_used.len() as u16;
        self.packed_schemas_used.push(global_idx);
        pos
    }

    /// A local past the window, in a slot of the spill scope.
    fn is_wide(register: u32) -> bool {
        register >= SPILLED
    }

    /// The spill register and the slot of a spilled local.
    fn spill_slot(&self, register: u32) -> Result<(u8, i32), LowerError> {
        let (spill, _) = self
            .layout
            .spill
            .ok_or_else(|| LowerError::Internal("a spilled local without a spill scope".into()))?;
        Ok((Self::r8(spill)?, (register - SPILLED) as i32))
    }

    /// A temporary above the stack, for shuttling a wide local.
    fn scratch(&mut self) -> Result<u8, LowerError> {
        let depth = self.stack.len();
        if self.spilled(depth) {
            return self.rotating();
        }
        self.max_scratch = self.max_scratch.max(depth as u32 + 1);
        Self::r8(self.temp(depth))
    }

    /// Emits `build` on local register `register`: directly in the window,
    /// or past it on a scratch temporary loaded from it (`load`) and stored
    /// back to it (`store`).
    fn on_local(
        &mut self,
        register: u32,
        load: bool,
        store: bool,
        build: impl FnOnce(&mut CodeBuilder, u8) -> u32,
    ) -> Result<(), LowerError> {
        if !Self::is_wide(register) {
            let a = Self::r8(register)?;
            self.emit(|b| build(b, a));
            return Ok(());
        }
        let scratch = self.scratch()?;
        let (spill, slot) = self.spill_slot(register)?;
        if load {
            self.emit(|b| b.ab_int(Opcode::LoadSlot, scratch, spill, slot));
        }
        self.emit(|b| build(b, scratch));
        if store {
            self.emit(|b| b.ab_int(Opcode::StoreSlot, scratch, spill, slot));
        }
        Ok(())
    }

    fn r8(register: u32) -> Result<u8, LowerError> {
        u8::try_from(register)
            .map_err(|_| LowerError::unsupported("functions with more than 256 registers"))
    }

    // ---- emission ----

    fn emit(&mut self, build: impl FnOnce(&mut CodeBuilder) -> u32) -> u32 {
        let pc = build(&mut self.builder);
        self.origins.push(self.pc);
        self.last_dest = None;
        self.last_dest_uncovered_borrow = (false, false);
        pc
    }

    fn emit_jump(&mut self, build: impl FnOnce(&mut CodeBuilder) -> u32, target: usize) {
        if !self.borrowed_temps.is_empty() {
            self.label_borrowed_temps
                .entry(target)
                .or_default()
                .extend(self.borrowed_temps.iter().copied());
        }
        if !self.param_borrowed_temps.is_empty() {
            self.label_param_borrowed_temps
                .entry(target)
                .or_default()
                .extend(self.param_borrowed_temps.iter().copied());
        }
        let pc = self.emit(build);
        self.fixups.push((pc, target));
    }

    fn merge_borrowed_temps_at_label(&mut self, pc: usize, depth: u32) {
        let can_fallthrough = pc > 0
            && self.analysis.depth[pc - 1].is_some()
            && !matches!(
                self.code[pc - 1],
                Instruction::Goto(_)
                    | Instruction::Return
                    | Instruction::ReturnDerived(_)
                    | Instruction::Throw
                    | Instruction::ThrowDeleteSuper
                    | Instruction::ThrowReadOnly(_)
                    | Instruction::ThrowIteratorMissingThrow
            );
        if !can_fallthrough {
            self.borrowed_temps.clear();
            self.param_borrowed_temps.clear();
        }
        if let Some(inc) = self.label_borrowed_temps.remove(&pc) {
            self.borrowed_temps.extend(inc);
        }
        if let Some(inc) = self.label_param_borrowed_temps.remove(&pc) {
            self.param_borrowed_temps.extend(inc);
        }
        let max_live_temp = if self.spilled(depth as usize) {
            self.temp_base + self.layout.temp_registers
        } else {
            self.temp(depth as usize)
        };
        self.borrowed_temps.retain(|&t| t < max_live_temp);
        self.param_borrowed_temps
            .retain(|&t| t < max_live_temp && !self.borrowed_temps.contains(&t));
    }

    /// A jump that writes `register` for the depth just above the stack on
    /// the way to `target`: through a stub that stores it when that depth is
    /// in the spill scope.
    fn emit_storing_jump(
        &mut self,
        build: impl FnOnce(&mut CodeBuilder) -> u32,
        register: u8,
        target: usize,
    ) {
        let depth = self.stack.len();
        if self.spilled(depth) {
            let pc = self.emit(build);
            self.store_stubs
                .push((pc, register, self.temp(depth), target));
        } else {
            self.emit_jump(build, target);
        }
    }

    /// A back edge from `pc` to a loop whose first lowered instruction is
    /// a compare-jump out of it repeats that test, negated, as a jump to the
    /// loop's body: an iteration runs one branch instead of a jump and the
    /// test. The test reads registers only and the back edge is in the
    /// test's handler regions, so the copy behaves as the original;
    /// leaving the loop jumps to the test's exit unless that is next.
    fn invert_back_edge(&mut self, pc: usize, target: usize) -> bool {
        let Some(head) = self.labels[target] else {
            return false;
        };
        let Some(&test) = self.builder.code().get(head as usize) else {
            return false;
        };
        let Some(mut repeat) = negated_jump(test) else {
            return false;
        };
        let Some(&(_, exit)) = self.fixups.iter().find(|&&(at, _)| at == head) else {
            return false;
        };
        if self.analysis.regions[pc] != self.analysis.regions[target] {
            return false;
        }
        repeat.imm = head + 1;
        self.emit(|b| b.raw(repeat));
        let next = (pc + 1..self.code.len()).find(|&at| self.analysis.depth[at].is_some());
        if next != Some(exit) {
            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), exit);
        }
        true
    }

    /// `dst = src` between registers and spill slots.
    fn mov(&mut self, dst: u32, src: u32) -> Result<(), LowerError> {
        if dst == src {
            return Ok(());
        }
        match (Self::is_wide(dst), Self::is_wide(src)) {
            (false, false) => {
                let (d8, s8) = (Self::r8(dst)?, Self::r8(src)?);
                if dst >= self.temp_base && self.param_borrowed_temps.contains(&src) {
                    self.emit(|b| b.ab(Opcode::BorrowReg, d8, s8));
                    self.borrowed_temps.remove(&dst);
                    self.param_borrowed_temps.insert(dst);
                } else if dst >= self.temp_base
                    && (self.borrowed_temps.contains(&src) || self.is_borrowed_sub_local_reg(src))
                {
                    self.emit(|b| b.ab(Opcode::BorrowReg, d8, s8));
                    self.param_borrowed_temps.remove(&dst);
                    self.borrowed_temps.insert(dst);
                } else {
                    self.borrowed_temps.remove(&dst);
                    self.param_borrowed_temps.remove(&dst);
                    self.emit(|b| b.ab(Opcode::Mov, d8, s8));
                }
            }
            (false, true) => {
                self.borrowed_temps.remove(&dst);
                self.param_borrowed_temps.remove(&dst);
                let dst = Self::r8(dst)?;
                let (spill, slot) = self.spill_slot(src)?;
                self.emit(|b| b.ab_int(Opcode::LoadSlot, dst, spill, slot));
            }
            (true, false) => {
                if self.unique_temps.remove(&src) || self.borrowed_temps.remove(&src) {
                    let sr = Self::r8(src)?;
                    self.emit(|b| b.a(Opcode::EscapeReg, sr));
                }
                let src = Self::r8(src)?;
                let (spill, slot) = self.spill_slot(dst)?;
                self.emit(|b| b.ab_int(Opcode::StoreSlot, src, spill, slot));
            }
            (true, true) => {
                let transfer = self.transfer()?;
                self.mov(u32::from(transfer), src)?;
                self.mov(dst, u32::from(transfer))?;
            }
        }
        Ok(())
    }

    /// Exchanges two registers or spill slots.
    fn swap(&mut self, a: u32, b: u32) -> Result<(), LowerError> {
        let mut registers = [0; 2];
        for (register, location) in registers.iter_mut().zip([a, b]) {
            *register = if Self::is_wide(location) {
                let scratch = self.rotating()?;
                self.mov(u32::from(scratch), location)?;
                scratch
            } else {
                Self::r8(location)?
            };
        }
        let [ra, rb] = registers;
        self.emit(|builder| builder.ab(Opcode::Swap, ra, rb));
        if !Self::is_wide(a) && !Self::is_wide(b) {
            let swap_set = |set: &mut FxHashSet<u32>| {
                let ha = set.contains(&a);
                let hb = set.contains(&b);
                if ha != hb {
                    if ha {
                        set.remove(&a);
                        set.insert(b);
                    } else {
                        set.remove(&b);
                        set.insert(a);
                    }
                }
            };
            swap_set(&mut self.unique_temps);
            swap_set(&mut self.borrowed_temps);
            swap_set(&mut self.param_borrowed_temps);
        }
        self.mov(a, u32::from(ra))?;
        self.mov(b, u32::from(rb))
    }

    /// Loads a non-register entry into `dst` (always as a standard boxed JS `Value`).
    fn load(&mut self, dst: u32, entry: Entry) -> Result<(), LowerError> {
        if let Entry::Reg(src) = entry {
            if !Self::is_wide(dst) && !Self::is_wide(src) {
                if self.is_borrowed_param_reg(src) {
                    let (d, s) = (Self::r8(dst)?, Self::r8(src)?);
                    self.emit(|b| b.ab(Opcode::BorrowReg, d, s));
                    if dst >= self.temp_base {
                        self.param_borrowed_temps.insert(dst);
                    }
                    return Ok(());
                }
                if self.is_borrowed_or_unique_reg(src) {
                    let (d, s) = (Self::r8(dst)?, Self::r8(src)?);
                    self.emit(|b| b.ab(Opcode::BorrowReg, d, s));
                    if dst >= self.temp_base {
                        self.borrowed_temps.insert(dst);
                    }
                    return Ok(());
                }
            }
            return self.mov(dst, src);
        }
        if Self::is_wide(dst) && !matches!(entry, Entry::Canon | Entry::CanonF32 | Entry::Marker) {
            let transfer = self.transfer()?;
            self.load(u32::from(transfer), entry)?;
            return self.mov(dst, u32::from(transfer));
        }
        let a = Self::r8(dst)?;
        match entry {
            Entry::Canon | Entry::CanonF32 | Entry::Marker | Entry::Reg(_) => {
                return Err(LowerError::Internal("load of a register entry".into()));
            }
            Entry::F32Reg(src) => {
                #[cfg(feature = "f32")]
                {
                    let b = Self::r8(src)?;
                    self.emit(|builder| {
                        builder.ab_int(
                            Opcode::F32Unary,
                            a,
                            b,
                            oxide_core::bytecode::f32_unary::FROM_F32,
                        )
                    });
                }
                #[cfg(not(feature = "f32"))]
                {
                    let _ = (a, src);
                    return Err(LowerError::Internal("f32 disabled".into()));
                }
            }
            Entry::F32Const(bits) => {
                let f = f32::from_bits(bits as u32);
                let d = f64::from(f);
                if !(d == 0.0 && d.is_sign_negative())
                    && d.fract() == 0.0
                    && d >= f64::from(i32::MIN)
                    && d <= f64::from(i32::MAX)
                {
                    self.emit(|b| b.a_int(Opcode::LoadInt, a, d as i32));
                } else {
                    let slot = self.pool.len() as u32;
                    self.pool.push(CoreValue::number(d));
                    self.emit(|b| b.a_const(Opcode::LoadConst, a, slot));
                }
            }
            Entry::Int(value) => {
                self.emit(|b| b.a_int(Opcode::LoadInt, a, value));
            }
            Entry::Undefined => {
                self.emit(|b| b.a(Opcode::LoadUndefined, a));
            }
            Entry::Null => {
                self.emit(|b| b.a(Opcode::LoadNull, a));
            }
            Entry::Bool(true) => {
                self.emit(|b| b.a(Opcode::LoadTrue, a));
            }
            Entry::Bool(false) => {
                self.emit(|b| b.a(Opcode::LoadFalse, a));
            }
            Entry::Const(index) => {
                self.emit(|b| b.a_const(Opcode::LoadConst, a, index));
            }
        }
        Ok(())
    }

    #[inline]
    fn is_temp_borrowed(&self, temp: u32) -> bool {
        self.borrowed_temps.contains(&temp) || self.param_borrowed_temps.contains(&temp)
    }

    #[inline]
    fn is_borrowed_param_reg(&self, reg: u32) -> bool {
        ((1..=8).contains(&reg) && (self.perceus.unit_borrow_args & (1u8 << (reg - 1))) != 0)
            || self.param_borrowed_temps.contains(&reg)
    }

    #[inline]
    fn is_borrowed_sub_local_reg(&self, reg: u32) -> bool {
        !self.perceus.clear_borrowed_before_return.is_empty()
            && self
                .perceus
                .clear_borrowed_before_return
                .iter()
                .any(|&l| self.local_register(l) == reg)
    }

    #[inline]
    fn is_borrowed_or_unique_reg(&self, reg: u32) -> bool {
        if reg >= 256 {
            return false;
        }
        if reg == 1
            && self.perceus.unit_perceus_unique
            && self.perceus.move_param0_to_local.is_none()
        {
            return true;
        }
        if self.borrowed_temps.contains(&reg)
            || self.unique_temps.contains(&reg)
            || self.is_borrowed_sub_local_reg(reg)
        {
            return true;
        }
        self.perceus
            .tracked_locals
            .iter()
            .any(|&l| self.local_register(l) == reg)
    }

    /// True if reading a non-primitive field/element from `reg` can yield
    /// `STATE_BORROWED_TREE` or `STATE_BORROWED_LOCAL` in `validate.rs`.
    #[inline]
    fn reg_produces_borrowed_field(&self, reg: u32) -> bool {
        if reg >= 256 {
            return false;
        }
        if reg == 1
            && self.perceus.unit_perceus_unique
            && (self.perceus.unit_perceus_flags & oxide_core::bytecode::perceus_flags::TREE_PARAM0)
                != 0
        {
            return true;
        }
        if self.is_borrowed_param_reg(reg)
            && (self.perceus.unit_perceus_flags & oxide_core::bytecode::perceus_flags::TREE_BORROW)
                != 0
        {
            return true;
        }
        if self.borrowed_temps.contains(&reg) || self.is_borrowed_sub_local_reg(reg) {
            return true;
        }
        self.perceus
            .tracked_locals
            .iter()
            .any(|&l| self.local_register(l) == reg)
    }

    /// Emits `LoadUndefined` for any borrowed stack temporaries strictly above
    /// the current `self.stack.len()` so popped temporaries never hold a stale
    /// `STATE_BORROWED_TREE` / `STATE_BORROWED_LOCAL` / `STATE_BORROWED_PARAM`.
    fn clear_popped_borrowed_above(&mut self) -> Result<(), LowerError> {
        if self.borrowed_temps.is_empty() && self.param_borrowed_temps.is_empty() {
            return Ok(());
        }
        let cutoff = if self.spilled(self.stack.len()) {
            return Ok(());
        } else {
            self.temp(self.stack.len())
        };
        let mut to_clear: Vec<u32> = self
            .borrowed_temps
            .iter()
            .chain(self.param_borrowed_temps.iter())
            .copied()
            .filter(|&r| r >= cutoff)
            .collect();
        if to_clear.is_empty() {
            return Ok(());
        }
        to_clear.sort_unstable();
        to_clear.dedup();
        for r in to_clear {
            self.borrowed_temps.remove(&r);
            self.param_borrowed_temps.remove(&r);
            let r8 = Self::r8(r)?;
            self.emit(|b| b.a(Opcode::LoadUndefined, r8));
        }
        self.last_dest = None;
        Ok(())
    }

    fn clear_clobbered_borrowed_from(&mut self, first_reg: u32) {
        if !self.borrowed_temps.is_empty() {
            self.borrowed_temps.retain(|&r| r < first_reg);
        }
        if !self.param_borrowed_temps.is_empty() {
            self.param_borrowed_temps.retain(|&r| r < first_reg);
        }
    }

    #[inline]
    fn is_f32_reg(&self, reg: u32) -> bool {
        self.has_ts_f32
            && reg < 256
            && (self.f32_regs[(reg / 64) as usize] & (1u64 << (reg % 64))) != 0
    }

    #[inline]
    fn is_f32_array_reg(&self, reg: u32) -> bool {
        self.has_ts_f32
            && reg < 256
            && (self.f32_array_regs[(reg / 64) as usize] & (1u64 << (reg % 64))) != 0
    }

    #[cfg_attr(not(feature = "f32"), allow(dead_code))]
    #[inline]
    fn is_numeric_hint_reg(&self, reg: u32) -> bool {
        self.has_ts_f32
            && reg < 256
            && (self.numeric_hint_regs[(reg / 64) as usize] & (1u64 << (reg % 64))) != 0
    }

    #[cfg_attr(not(feature = "f32"), allow(dead_code))]
    #[inline]
    fn is_f32_entry(&self, entry: Entry) -> bool {
        matches!(
            entry,
            Entry::CanonF32 | Entry::F32Reg(_) | Entry::F32Const(_)
        )
    }

    #[cfg_attr(not(feature = "f32"), allow(dead_code))]
    #[inline]
    fn is_f32_array_at(&self, depth: usize) -> bool {
        if !self.has_ts_f32 {
            return false;
        }
        match self.stack[depth] {
            Entry::Reg(r) => self.is_f32_array_reg(r),
            Entry::Canon => depth < 64 && (self.f32_array_depths & (1u64 << depth)) != 0,
            _ => false,
        }
    }

    /// True when `entry` is guaranteed numeric (never a string/BigInt/object) so
    /// `+` or relational comparison against an `f32` operand can safely use `*F32`.
    #[cfg_attr(not(feature = "f32"), allow(dead_code))]
    #[inline]
    fn is_safe_f32_partner(&self, entry: Entry, allow_canon: bool) -> bool {
        match entry {
            Entry::CanonF32 | Entry::F32Reg(_) | Entry::F32Const(_) | Entry::Int(_) => true,
            Entry::Const(slot) => self.pool[slot as usize].is_number(),
            Entry::Reg(r) => self.is_numeric_hint_reg(r),
            Entry::Canon => allow_canon,
            _ => false,
        }
    }

    /// Returns the register holding `depth` as an unboxed `f32` value.
    #[cfg(feature = "f32")]
    fn operand_f32(&mut self, depth: usize) -> Result<u8, LowerError> {
        let dst = Self::r8(self.temp(depth))?;
        self.max_scratch = self.max_scratch.max(depth as u32 + 1);
        match self.stack[depth] {
            Entry::CanonF32 => Ok(dst),
            Entry::F32Reg(reg) => Self::r8(reg),
            Entry::F32Const(bits) => {
                self.emit(|b| b.a_int(Opcode::LoadInt, dst, bits));
                self.stack[depth] = Entry::CanonF32;
                Ok(dst)
            }
            Entry::Int(i) => {
                let bits = (i as f32).to_bits() as i32;
                self.emit(|b| b.a_int(Opcode::LoadInt, dst, bits));
                self.stack[depth] = Entry::CanonF32;
                Ok(dst)
            }
            Entry::Const(slot) if self.pool[slot as usize].as_f64().is_some() => {
                let d = self.pool[slot as usize].as_f64().unwrap();
                let bits = (d as f32).to_bits() as i32;
                self.emit(|b| b.a_int(Opcode::LoadInt, dst, bits));
                self.stack[depth] = Entry::CanonF32;
                Ok(dst)
            }
            Entry::Canon => {
                // If `temp(depth)` was just produced by `GetElem`, upgrade in-place to `GetF32Elem`!
                if let Some((at, written)) = self.last_dest
                    && written == u32::from(dst)
                    && at + 1 == self.builder.pc()
                    && self.builder.code()[at as usize].op == Opcode::GetElem
                {
                    self.builder.set_op(at, Opcode::GetF32Elem);
                    self.stack[depth] = Entry::CanonF32;
                    return Ok(dst);
                }
                self.emit(|b| {
                    b.ab_int(
                        Opcode::F32Unary,
                        dst,
                        dst,
                        oxide_core::bytecode::f32_unary::TO_F32,
                    )
                });
                self.stack[depth] = Entry::CanonF32;
                Ok(dst)
            }
            Entry::Reg(r) => {
                let src = Self::r8(r)?;
                self.emit(|b| {
                    b.ab_int(
                        Opcode::F32Unary,
                        dst,
                        src,
                        oxide_core::bytecode::f32_unary::TO_F32,
                    )
                });
                self.stack[depth] = Entry::CanonF32;
                Ok(dst)
            }
            _ => {
                let src = self.operand(depth)?;
                self.emit(|b| {
                    b.ab_int(
                        Opcode::F32Unary,
                        dst,
                        src,
                        oxide_core::bytecode::f32_unary::TO_F32,
                    )
                });
                self.stack[depth] = Entry::CanonF32;
                Ok(dst)
            }
        }
    }

    #[cfg(feature = "f32")]
    fn push_result_f32(&mut self, pc: u32) -> Result<(), LowerError> {
        let depth = self.stack.len();
        if depth < 64 {
            self.f32_array_depths &= !(1u64 << depth);
        }
        let temp = self.temp(depth);
        let had_borrowed = self.borrowed_temps.remove(&temp);
        let had_param_borrowed = self.param_borrowed_temps.remove(&temp);
        if self.spilled(depth) {
            let scratch = self.result_scratch;
            self.emit(|b| {
                b.ab_int(
                    Opcode::F32Unary,
                    scratch,
                    scratch,
                    oxide_core::bytecode::f32_unary::FROM_F32,
                )
            });
            self.written(depth, scratch)?;
            self.stack.push(Entry::Canon);
            return Ok(());
        }
        self.stack.push(Entry::CanonF32);
        self.max_scratch = self.max_scratch.max(self.stack.len() as u32);
        self.last_dest = Some((pc, temp));
        self.last_dest_uncovered_borrow = (had_borrowed, had_param_borrowed);
        Ok(())
    }

    /// Makes the entry at `depth` canonical (boxed JS `Value`).
    fn materialize(&mut self, depth: usize) -> Result<(), LowerError> {
        let entry = self.stack[depth];
        self.max_scratch = self.max_scratch.max(depth as u32 + 1);
        match entry {
            Entry::Canon | Entry::Marker => {}
            #[cfg(feature = "f32")]
            Entry::CanonF32 => {
                if self.spilled(depth) {
                    let tr = self.transfer()?;
                    self.mov(u32::from(tr), self.temp(depth))?;
                    self.emit(|b| {
                        b.ab_int(
                            Opcode::F32Unary,
                            tr,
                            tr,
                            oxide_core::bytecode::f32_unary::FROM_F32,
                        )
                    });
                    self.mov(self.temp(depth), u32::from(tr))?;
                } else {
                    let r = Self::r8(self.temp(depth))?;
                    self.emit(|b| {
                        b.ab_int(
                            Opcode::F32Unary,
                            r,
                            r,
                            oxide_core::bytecode::f32_unary::FROM_F32,
                        )
                    });
                }
                if depth < 64 {
                    self.f32_array_depths &= !(1u64 << depth);
                }
                self.stack[depth] = Entry::Canon;
            }
            _ => {
                let is_arr = matches!(entry, Entry::Reg(r) if self.is_f32_array_reg(r));
                self.load(self.temp(depth), entry)?;
                if depth < 64 {
                    if is_arr {
                        self.f32_array_depths |= 1u64 << depth;
                    } else {
                        self.f32_array_depths &= !(1u64 << depth);
                    }
                }
                self.stack[depth] = Entry::Canon;
            }
        }
        Ok(())
    }

    /// Rule 1.
    fn materialize_all(&mut self) -> Result<(), LowerError> {
        for depth in 0..self.stack.len() {
            self.materialize(depth)?;
            if !self.spilled(depth) {
                let t = self.temp(depth);
                if self.unique_temps.remove(&t) || self.borrowed_temps.remove(&t) {
                    let tr = Self::r8(t)?;
                    self.emit(|b| b.a(Opcode::EscapeReg, tr));
                }
            }
        }
        self.clear_popped_borrowed_above()?;
        Ok(())
    }

    /// The register holding the entry at `depth`, loading a constant into
    /// its temporary first; a slot's value or a constant of a depth in the
    /// spill scope comes in a scratch register.
    fn operand(&mut self, depth: usize) -> Result<u8, LowerError> {
        match self.stack[depth] {
            Entry::Canon if self.spilled(depth) => {
                let scratch = self.rotating()?;
                self.mov(u32::from(scratch), self.temp(depth))?;
                Ok(scratch)
            }
            Entry::Canon => Self::r8(self.temp(depth)),
            Entry::Reg(register) => Self::r8(register),
            Entry::Marker => Err(LowerError::Internal("catch marker used as a value".into())),
            entry if self.spilled(depth) && entry != Entry::CanonF32 => {
                let scratch = self.rotating()?;
                self.load(u32::from(scratch), entry)?;
                Ok(scratch)
            }
            _ => {
                self.materialize(depth)?;
                if self.spilled(depth) {
                    let scratch = self.rotating()?;
                    self.mov(u32::from(scratch), self.temp(depth))?;
                    Ok(scratch)
                } else {
                    Self::r8(self.temp(depth))
                }
            }
        }
    }

    /// The register holding the entry at `depth` once it is canonical.
    fn canonical(&mut self, depth: usize) -> Result<u8, LowerError> {
        self.materialize(depth)?;
        self.operand(depth)
    }

    /// Loads the entry at `depth`, whatever its kind, into `dst` (as a boxed JS `Value`).
    fn copy_entry(&mut self, dst: u32, depth: usize) -> Result<(), LowerError> {
        match self.stack[depth] {
            Entry::Canon => self.mov(dst, self.temp(depth)),
            #[cfg(feature = "f32")]
            Entry::CanonF32 => {
                let from_f32 = oxide_core::bytecode::f32_unary::FROM_F32;
                if !Self::is_wide(dst) && !Self::is_wide(self.temp(depth)) {
                    let (d, s) = (Self::r8(dst)?, Self::r8(self.temp(depth))?);
                    self.emit(|b| b.ab_int(Opcode::F32Unary, d, s, from_f32));
                    Ok(())
                } else {
                    let tr = self.transfer()?;
                    self.mov(u32::from(tr), self.temp(depth))?;
                    self.emit(|b| b.ab_int(Opcode::F32Unary, tr, tr, from_f32));
                    self.mov(dst, u32::from(tr))
                }
            }
            entry => self.load(dst, entry),
        }
    }

    fn copy_popped_boxed(
        &mut self,
        dst: u32,
        val_depth: usize,
        entry: Entry,
    ) -> Result<(), LowerError> {
        match entry {
            Entry::Canon => self.mov(dst, self.temp(val_depth)),
            #[cfg(feature = "f32")]
            Entry::CanonF32 => {
                let from_f32 = oxide_core::bytecode::f32_unary::FROM_F32;
                if !Self::is_wide(dst) && !Self::is_wide(self.temp(val_depth)) {
                    let (d, s) = (Self::r8(dst)?, Self::r8(self.temp(val_depth))?);
                    self.emit(|b| b.ab_int(Opcode::F32Unary, d, s, from_f32));
                    Ok(())
                } else {
                    let tr = self.transfer()?;
                    self.mov(u32::from(tr), self.temp(val_depth))?;
                    self.emit(|b| b.ab_int(Opcode::F32Unary, tr, tr, from_f32));
                    self.mov(dst, u32::from(tr))
                }
            }
            other => self.load(dst, other),
        }
    }

    /// The register an instruction writes the temporary of `depth` into: the
    /// temporary, or a scratch register that [`Self::written`] stores.
    fn dest(&mut self, depth: usize) -> Result<u8, LowerError> {
        if self.spilled(depth) {
            self.rotating()
        } else {
            Self::r8(self.temp(depth))
        }
    }

    /// Stores what an instruction wrote to the register of [`Self::dest`]
    /// or [`Self::temps_window`] into the temporary of `depth`.
    fn written(&mut self, depth: usize, register: u8) -> Result<(), LowerError> {
        self.mov(self.temp(depth), u32::from(register))
    }

    /// Consecutive registers for the canonical temporaries of
    /// `base..base + count`, which an instruction reads or writes as a
    /// range: the temporaries themselves, or once the range reaches the
    /// spill scope a run of scratch registers holding copies of the first
    /// `loaded`.
    fn temps_window(&mut self, base: usize, count: usize, loaded: usize) -> Result<u8, LowerError> {
        if !self.spilled(base + count - 1) {
            return Self::r8(self.temp(base));
        }
        let run = self.scratch_run(count)?;
        for index in 0..loaded {
            self.mov(u32::from(run) + index as u32, self.temp(base + index))?;
        }
        Ok(run)
    }

    /// Stores the members `range` of a run of [`Self::temps_window`] back.
    fn temps_written(
        &mut self,
        run: u8,
        base: usize,
        range: std::ops::Range<usize>,
    ) -> Result<(), LowerError> {
        for index in range {
            self.mov(self.temp(base + index), u32::from(run) + index as u32)?;
        }
        Ok(())
    }

    /// Marks a record copied out of the spill scope done in its slot before
    /// an operation that marks the copy done before what may throw
    /// (`IterNext`'s and `IterNextRaw`'s call of `next`, `IterResult`'s
    /// reads, `IterClose`'s call of `return`): a throw leaves the record
    /// done for the closing stub, which reads the slots. The operation's
    /// own value is stored back after it.
    fn mark_record_done(&mut self, run: u8, record: usize) -> Result<(), LowerError> {
        if u32::from(run) != self.temp(record) {
            let done = self.temp(record + 2);
            self.load(done, Entry::Bool(true))?;
        }
        Ok(())
    }

    fn pop(&mut self) -> Result<(usize, Entry), LowerError> {
        let entry = self
            .stack
            .pop()
            .ok_or_else(|| LowerError::Internal("symbolic stack underflow".into()))?;
        Ok((self.stack.len(), entry))
    }

    /// Reads the top `count` entries as registers and pops them; returns the
    /// depth of the lowest.
    fn pop_operands<const N: usize>(&mut self) -> Result<(usize, [u8; N]), LowerError> {
        let base = self
            .stack
            .len()
            .checked_sub(N)
            .ok_or_else(|| LowerError::Internal("symbolic stack underflow".into()))?;
        let mut registers = [0; N];
        for (index, register) in registers.iter_mut().enumerate() {
            *register = self.operand(base + index)?;
        }
        self.stack.truncate(base);
        Ok((base, registers))
    }

    /// The destination of a value pushed now.
    fn result_register(&mut self) -> Result<u8, LowerError> {
        let depth = self.stack.len();
        if self.spilled(depth) {
            self.result_scratch = self.rotating()?;
            return Ok(self.result_scratch);
        }
        Self::r8(self.temp(depth))
    }

    /// Records the value written by the instruction at `pc` as the new top.
    fn push_result(&mut self, pc: u32) -> Result<(), LowerError> {
        let depth = self.stack.len();
        if depth < 64 {
            self.f32_array_depths &= !(1u64 << depth);
        }
        let temp = self.temp(depth);
        let had_borrowed = self.borrowed_temps.remove(&temp);
        let had_param_borrowed = self.param_borrowed_temps.remove(&temp);
        if self.spilled(depth) {
            self.written(depth, self.result_scratch)?;
            self.stack.push(Entry::Canon);
            return Ok(());
        }
        self.stack.push(Entry::Canon);
        self.max_scratch = self.max_scratch.max(self.stack.len() as u32);
        self.last_dest = Some((pc, temp));
        self.last_dest_uncovered_borrow = (had_borrowed, had_param_borrowed);
        Ok(())
    }

    /// Rule 2: entries aliasing `register` become canonical before it is
    /// written. Returns whether any did.
    fn spill_aliases(&mut self, register: u32) -> Result<bool, LowerError> {
        let mut spilled = false;
        for depth in 0..self.stack.len() {
            if self.stack[depth] == Entry::Reg(register) {
                self.materialize(depth)?;
                spilled = true;
            } else if self.stack[depth] == Entry::F32Reg(register) {
                self.max_scratch = self.max_scratch.max(depth as u32 + 1);
                self.mov(self.temp(depth), register)?;
                if depth < 64 {
                    self.f32_array_depths &= !(1u64 << depth);
                }
                self.stack[depth] = Entry::CanonF32;
                spilled = true;
            }
        }
        Ok(spilled)
    }

    /// Stores the popped `entry` (from `depth`) into a plain register,
    /// retargeting its producer when it only wrote the temporary.
    fn store_register(
        &mut self,
        register: u32,
        depth: usize,
        entry: Entry,
    ) -> Result<(), LowerError> {
        let producer = self.last_dest;
        let uncovered = self.last_dest_uncovered_borrow;
        let spilled = self.spill_aliases(register)?;
        #[cfg(feature = "f32")]
        if self.is_f32_reg(register) {
            let dst = Self::r8(register)?;
            match entry {
                Entry::CanonF32 => {
                    let temp = self.temp(depth);
                    match producer {
                        Some((pc, written)) if written == temp && !spilled => {
                            self.builder.retarget(pc, dst);
                            self.last_dest = None;
                            self.last_dest_uncovered_borrow = (false, false);
                            if u32::from(dst) != temp && (uncovered.0 || uncovered.1) {
                                if uncovered.0 {
                                    self.borrowed_temps.insert(temp);
                                }
                                if uncovered.1 {
                                    self.param_borrowed_temps.insert(temp);
                                }
                                self.clear_popped_borrowed_above()?;
                            }
                        }
                        _ => self.mov(register, temp)?,
                    }
                }
                Entry::F32Reg(src) => self.mov(register, src)?,
                Entry::F32Const(bits) => {
                    self.emit(|b| b.a_int(Opcode::LoadInt, dst, bits));
                }
                Entry::Int(i) => {
                    self.emit(|b| b.a_int(Opcode::LoadInt, dst, (i as f32).to_bits() as i32));
                }
                Entry::Undefined => {
                    self.emit(|b| b.a_int(Opcode::LoadInt, dst, f32::NAN.to_bits() as i32));
                }
                Entry::Null | Entry::Bool(false) => {
                    self.emit(|b| b.a_int(Opcode::LoadInt, dst, 0));
                }
                Entry::Bool(true) => {
                    self.emit(|b| b.a_int(Opcode::LoadInt, dst, 1.0f32.to_bits() as i32));
                }
                Entry::Const(slot) if self.pool[slot as usize].as_f64().is_some() => {
                    let d = self.pool[slot as usize].as_f64().unwrap();
                    self.emit(|b| b.a_int(Opcode::LoadInt, dst, (d as f32).to_bits() as i32));
                }
                Entry::Canon => {
                    let temp = self.temp(depth);
                    let _ = self.unique_temps.remove(&temp);
                    if let Some((pc, written)) = producer
                        && written == temp
                        && !spilled
                        && pc + 1 == self.builder.pc()
                        && self.builder.code()[pc as usize].op == Opcode::GetElem
                    {
                        self.builder.set_op(pc, Opcode::GetF32Elem);
                        self.builder.retarget(pc, dst);
                        self.last_dest = None;
                        self.last_dest_uncovered_borrow = (false, false);
                        if u32::from(dst) != temp && (uncovered.0 || uncovered.1) {
                            if uncovered.0 {
                                self.borrowed_temps.insert(temp);
                            }
                            if uncovered.1 {
                                self.param_borrowed_temps.insert(temp);
                            }
                            self.clear_popped_borrowed_above()?;
                        }
                    } else {
                        let src = Self::r8(temp)?;
                        self.emit(|b| {
                            b.ab_int(
                                Opcode::F32Unary,
                                dst,
                                src,
                                oxide_core::bytecode::f32_unary::TO_F32,
                            )
                        });
                    }
                }
                Entry::Reg(src) => {
                    let s = Self::r8(src)?;
                    self.emit(|b| {
                        b.ab_int(
                            Opcode::F32Unary,
                            dst,
                            s,
                            oxide_core::bytecode::f32_unary::TO_F32,
                        )
                    });
                }
                Entry::Marker => {
                    return Err(LowerError::Internal("store of a catch marker".into()));
                }
                other => {
                    self.load(register, other)?;
                    self.emit(|b| {
                        b.ab_int(
                            Opcode::F32Unary,
                            dst,
                            dst,
                            oxide_core::bytecode::f32_unary::TO_F32,
                        )
                    });
                }
            }
            return Ok(());
        }
        match entry {
            Entry::Canon => {
                let temp = self.temp(depth);
                let is_unique = self.unique_temps.remove(&temp);
                let is_borrowed =
                    self.borrowed_temps.remove(&temp) || self.param_borrowed_temps.remove(&temp);
                match producer {
                    Some((pc, written)) if written == temp && !spilled => {
                        let dst = Self::r8(register)?;
                        self.builder.retarget(pc, dst);
                        self.last_dest = None;
                        self.last_dest_uncovered_borrow = (false, false);
                        if u32::from(dst) != temp && (uncovered.0 || uncovered.1) {
                            if uncovered.0 {
                                self.borrowed_temps.insert(temp);
                            }
                            if uncovered.1 {
                                self.param_borrowed_temps.insert(temp);
                            }
                            self.clear_popped_borrowed_above()?;
                        }
                    }
                    _ if is_unique && !Self::is_wide(register) && !Self::is_wide(temp) => {
                        let (dst, src) = (Self::r8(register)?, Self::r8(temp)?);
                        self.emit(|b| b.ab(Opcode::MoveUnique, dst, src));
                    }
                    _ if is_borrowed && !Self::is_wide(register) && !Self::is_wide(temp) => {
                        let (dst, src) = (Self::r8(register)?, Self::r8(temp)?);
                        self.emit(|b| b.ab(Opcode::BorrowReg, dst, src));
                        if dst != src {
                            self.emit(|b| b.a(Opcode::LoadUndefined, src));
                        }
                    }
                    _ => self.mov(register, temp)?,
                }
            }
            Entry::CanonF32 => {
                let temp = self.temp(depth);
                self.copy_popped_boxed(register, depth, Entry::CanonF32)?;
                let _ = temp;
            }
            Entry::Marker => return Err(LowerError::Internal("store of a catch marker".into())),
            other => self.load(register, other)?,
        }
        Ok(())
    }

    fn check_init(&mut self, register: u32, name: PropertyKey) -> Result<(), LowerError> {
        if self.checked.insert(register) {
            self.on_local(register, true, false, |b, a| {
                b.a_key(Opcode::CheckInit, a, name)
            })?;
        }
        Ok(())
    }

    fn check_cell_init(&mut self, cell: u32, name: PropertyKey) -> Result<(), LowerError> {
        if self.checked.insert(cell) {
            self.on_local(cell, true, false, |b, a| {
                b.a_key(Opcode::CheckCellInit, a, name)
            })?;
        }
        Ok(())
    }

    /// Checks capture `closure` through a scratch temporary above the stack.
    fn check_captured_init(&mut self, closure: u16) -> Result<(), LowerError> {
        if !self.checked.insert(CAPTURE_BIT | u32::from(closure)) {
            return Ok(());
        }
        let name = self.closure_key(closure)?;
        let a = self.scratch()?;
        self.emit(|b| b.a_capture(Opcode::LoadCaptured, a, u32::from(closure)));
        self.emit(|b| b.a_key(Opcode::CheckInit, a, name));
        Ok(())
    }

    // ---- names and constants ----

    fn constant_string(&self, index: u32) -> Result<&'a JsString, LowerError> {
        match self
            .function
            .constants()
            .get(index as usize)
            .and_then(|constant| constant.as_primitive())
        {
            Some(PrimitiveValue::String(string)) => Ok(string),
            _ => Err(LowerError::Internal(format!(
                "constant {index} is not a string"
            ))),
        }
    }

    /// The key `string` spells, once per string of the tree.
    fn key(&mut self, string: &JsString) -> Result<PropertyKey, LowerError> {
        if let Some(&(_, key)) = self.tree.keys.get(&string.address()) {
            return Ok(key);
        }
        let heap = self.runtime.heap_mut();
        let key = match string.flat_latin1() {
            Some(bytes) => heap.property_key_latin1(bytes)?,
            None => heap.property_key_units(&string_units(string))?,
        };
        self.tree
            .keys
            .insert(string.address(), (string.clone(), key));
        Ok(key)
    }

    /// The key of a message or other text of the lowering's own.
    fn static_key(&mut self, text: &'static str) -> Result<PropertyKey, LowerError> {
        Ok(self.runtime.heap_mut().property_key(text)?)
    }

    fn name_key(&mut self, constant: u32) -> Result<PropertyKey, LowerError> {
        if let Some(&Some(key)) = self.name_keys.get(constant as usize) {
            return Ok(key);
        }
        let string = self.constant_string(constant)?;
        let key = self.key(string)?;
        if let Some(slot) = self.name_keys.get_mut(constant as usize) {
            *slot = Some(key);
        }
        Ok(key)
    }

    fn closure_key(&mut self, closure: u16) -> Result<PropertyKey, LowerError> {
        let variable = self
            .function
            .closure_variables()
            .get(closure as usize)
            .ok_or_else(|| LowerError::Internal("closure variable out of range".into()))?;
        match variable.name {
            ClosureVariableName::Constant(constant) => self.name_key(constant),
            _ => self.static_key(""),
        }
    }

    fn local_key(&mut self, local: u16) -> Result<PropertyKey, LowerError> {
        if let Some(&Some(key)) = self.local_keys.get(local as usize) {
            return Ok(key);
        }
        let function = self.function;
        let key = match function
            .local_definitions()
            .get(local as usize)
            .and_then(|definition| definition.name.as_ref())
        {
            Some(name) => self.key(name)?,
            None => self.static_key("")?,
        };
        if let Some(slot) = self.local_keys.get_mut(local as usize) {
            *slot = Some(key);
        }
        Ok(key)
    }

    /// An atom value for a string of the tree, once per string (the
    /// compilation pins or holds the atoms it interns, so the pool needs no
    /// rooting until it is attached).
    fn atom_value(&mut self, string: &JsString) -> Result<CoreValue, LowerError> {
        if let Some(&(_, atom)) = self.tree.atoms.get(&string.address()) {
            return Ok(CoreValue::string(atom));
        }
        let heap = self.runtime.heap_mut();
        let atom = match string.flat_latin1() {
            Some(bytes) => heap.intern_latin1(bytes)?,
            None => heap.intern_units(&string_units(string))?,
        };
        self.tree
            .atoms
            .insert(string.address(), (string.clone(), atom));
        Ok(CoreValue::string(atom))
    }

    fn pool_entry(&mut self, index: u32) -> Result<Entry, LowerError> {
        if let Some(&slot) = self.pool_index.get(index as usize)
            && slot != NO_SLOT
        {
            return Ok(Entry::Const(slot));
        }
        let constant = self
            .function
            .constants()
            .get(index as usize)
            .ok_or_else(|| LowerError::Internal(format!("constant {index} out of range")))?;
        if let Some((cooked, raw)) = constant.as_template_object() {
            let value = self.template_entry(cooked, raw)?;
            let slot = self.pool.len() as u32;
            self.pool.push(value);
            self.pool_index[index as usize] = slot;
            return Ok(Entry::Const(slot));
        }
        let Some(primitive) = constant.as_primitive() else {
            return Err(if constant.as_regexp().is_some() {
                LowerError::unsupported("RegExp literals")
            } else {
                LowerError::unsupported("constant kind")
            });
        };
        let value = match primitive {
            PrimitiveValue::Int(value) => return Ok(Entry::Int(*value)),
            PrimitiveValue::Float(value) => CoreValue::number(*value),
            PrimitiveValue::String(string) => {
                if is_tagged_int_atom(string) {
                    // QuickJS keeps a literal spelling an index up to 2^31 - 1
                    // as its own constant-pool string, not an atom: two such
                    // literals are distinct values (`Array.prototype.sort`'s
                    // identity shortcut observes this).
                    let heap = self.runtime.heap_mut();
                    let value = CoreValue::string(heap.alloc_string_units(&string_units(string))?);
                    heap.roots().push(value);
                    value
                } else {
                    self.atom_value(string)?
                }
            }
            PrimitiveValue::BigInt(value) => {
                let (negative, limbs) = value.to_u64_digits();
                let heap = self.runtime.heap_mut();
                let id = heap.alloc_bigint(negative, &limbs)?;
                let value = CoreValue::bigint(id);
                heap.roots().push(value);
                value
            }
        };
        let slot = self.pool.len() as u32;
        self.pool.push(value);
        self.pool_index[index as usize] = slot;
        Ok(Entry::Const(slot))
    }

    // ---- function entry ----

    fn prologue(&mut self) -> Result<(), LowerError> {
        // An async function returns its promise; the body runs
        // as a resumption from here.
        if self.function.metadata().function_kind == FunctionKind::Async {
            self.emit(|b| b.op(Opcode::AsyncStart));
        }
        if let Some((spill, slots)) = self.layout.spill {
            let spill = Self::r8(spill)?;
            self.emit(|b| b.a_count(Opcode::NewSpill, spill, slots));
        }
        if self.is_script {
            // Every name is checked before any binding is made,
            // in GlobalDeclarationInstantiation's passes (16.1.7 steps 3, 4,
            // 10 and 11): the lexical names, then every var and function
            // name against the lexical declarations, then whether the
            // global object can take each function, then each var.
            use oxide_core::bytecode::opcode::global;
            let mut declarations = Vec::new();
            let eval = self.global_flags();
            for index in 0..self.function.closure_variables().len() {
                let variable = self.function.closure_variables()[index];
                match variable.source {
                    ClosureSource::GlobalDeclaration => {
                        let key = self.closure_key(index as u16)?;
                        let declare = match (variable.is_lexical, variable.is_const) {
                            (false, _) => Opcode::DeclareGlobal,
                            (true, false) => Opcode::DeclareGlobalLet,
                            (true, true) => Opcode::DeclareGlobalConst,
                        };
                        let flags = if variable.kind == ClosureVariableKind::GlobalFunction {
                            eval | global::FUNCTION
                        } else {
                            eval
                        };
                        declarations.push((declare, flags, key));
                    }
                    ClosureSource::Global => {}
                    _ => return Err(LowerError::unsupported("script closure source")),
                }
            }
            let checks = [
                (|d: Opcode, _: u8| d != Opcode::DeclareGlobal) as fn(Opcode, u8) -> bool,
                |d, _| d == Opcode::DeclareGlobal,
                |d, f| d == Opcode::DeclareGlobal && f & global::FUNCTION != 0,
                |d, f| d == Opcode::DeclareGlobal && f & global::FUNCTION == 0,
            ];
            for (pass, selected) in checks.iter().enumerate() {
                for &(declare, flags, key) in &declarations {
                    if !selected(declare, flags) {
                        continue;
                    }
                    let (check, flags) = match pass {
                        0 => (Opcode::CheckGlobalLexical, flags),
                        1 => (Opcode::CheckGlobalVar, flags | global::LEXICAL_CONFLICT),
                        _ => (Opcode::CheckGlobalVar, flags | global::DEFINABLE),
                    };
                    self.emit(|b| b.raw(oxide_core::Insn::new(check, 0, flags, 0, key.raw())));
                }
            }
            for (declare, flags, key) in declarations {
                self.emit(|b| b.raw(oxide_core::Insn::new(declare, 0, flags, 0, key.raw())));
            }
        }
        let metadata = self.function.metadata();
        if let Some(local) = metadata.function_name_local {
            let register = self.local_register(local);
            self.on_local(register, false, true, |b, a| b.a(Opcode::LoadFunction, a))?;
        }
        for argument in 0..self.captured_arguments.len() {
            if self.captured_arguments[argument] {
                let register = Self::r8(self.argument_register(argument as u16))?;
                self.emit(|b| b.ab(Opcode::NewCell, register, register));
            }
        }
        #[cfg(feature = "f32")]
        if self.has_ts_f32 {
            let param_bound = usize::from(metadata.argument_count).min(8);
            for k in 0..param_bound {
                let r = self.argument_register(k as u16);
                if self.is_f32_reg(r) {
                    let r8 = Self::r8(r)?;
                    self.emit(|b| {
                        b.ab_int(
                            Opcode::F32Unary,
                            r8,
                            r8,
                            oxide_core::bytecode::f32_unary::TO_F32,
                        )
                    });
                }
            }
        }
        for slot in 0..self.layout.coalesced.physical_count {
            let register = self.layout.physical_local(slot);
            let (captured, lexical, is_f32, _) = self.layout.coalesced.slots[slot as usize];
            match (captured, lexical) {
                (true, true) => {
                    self.on_local(register, false, true, |b, a| b.a(Opcode::NewCellEmpty, a))?
                }
                (true, false) => {
                    self.on_local(register, true, true, |b, a| b.ab(Opcode::NewCell, a, a))?
                }
                (false, true) => {
                    self.on_local(register, false, true, |b, a| b.a(Opcode::LoadEmpty, a))?
                }
                (false, false) if is_f32 && self.is_f32_reg(register) => {
                    self.on_local(register, false, true, |b, a| {
                        b.a_int(Opcode::LoadInt, a, f32::NAN.to_bits() as i32)
                    })?
                }
                (false, false) => continue,
            };
        }
        Ok(())
    }

    // ---- the walk ----

    fn body(&mut self) -> Result<(), LowerError> {
        let mut pc = 0;
        while pc < self.code.len() {
            let Some(depth) = self.analysis.depth[pc] else {
                pc += 1;
                continue;
            };
            self.pc = pc;
            self.next_scratch = 0;
            if self.analysis.label[pc] {
                self.materialize_all()?;
                self.merge_borrowed_temps_at_label(pc, depth);
                self.f32_array_depths = 0;
                self.labels[pc] = Some(self.builder.pc());
                self.last_dest = None;
                self.checked.clear();
                // A Catch marker survives a join only above its region's
                // handler; every other entry is canonical.
                let markers: Vec<usize> = self
                    .analysis
                    .chain(pc)
                    .map(|(_, region)| region)
                    .filter(|region| !region.iterator)
                    .map(|region| region.marker_depth as usize)
                    .collect();
                self.stack.clear();
                for position in 0..depth as usize {
                    self.stack.push(if markers.contains(&position) {
                        Entry::Marker
                    } else {
                        Entry::Canon
                    });
                }
            } else if self.stack.len() != depth as usize {
                return Err(LowerError::Internal(format!(
                    "symbolic stack depth {} at {pc}, expected {depth}",
                    self.stack.len()
                )));
            }
            pc += self.instruction(pc)?;
        }
        Ok(())
    }

    /// Whether `pc` is reachable and not a join point, so the instruction
    /// before it may fuse with it.
    fn fusible(&self, pc: usize) -> bool {
        pc < self.code.len() && self.analysis.depth[pc].is_some() && !self.analysis.label[pc]
    }

    /// Lowers the instruction at `pc`; returns how many stack instructions
    /// it consumed.
    fn instruction(&mut self, pc: usize) -> Result<usize, LowerError> {
        use Instruction as I;
        if let Some(locals) = self.perceus.clear_locals_before_pc.remove(&pc) {
            for al in locals {
                let reg = self.local_register(al);
                if !Self::is_wide(reg) {
                    let r = Self::r8(reg)?;
                    self.emit(|b| b.a(Opcode::LoadUndefined, r));
                }
            }
        }
        let instruction = &self.code[pc];
        #[cfg(feature = "f32")]
        if self.has_ts_f32
            && let I::GetVar(cv) = *instruction
            && let Some(consumed) = self.try_lower_math_f32(pc, cv)?
        {
            return Ok(consumed);
        }
        if let Some(compare) = Compare::of(instruction) {
            return self.compare(compare, pc);
        }
        if let Some(op) = unary(instruction) {
            #[cfg(feature = "f32")]
            if self.has_ts_f32
                && matches!(op, Opcode::Neg | Opcode::Plus)
                && let Some(top) = self.stack.len().checked_sub(1)
                && !self.spilled(top)
                && self.is_f32_entry(self.stack[top])
            {
                if op == Opcode::Plus {
                    self.emit_drop_after_use(pc)?;
                    return Ok(1);
                }
                if let Entry::F32Const(bits) = self.stack[top] {
                    self.stack[top] = Entry::F32Const((bits as u32 ^ 0x8000_0000) as i32);
                    self.emit_drop_after_use(pc)?;
                    return Ok(1);
                }
                let src = self.operand_f32(top)?;
                self.stack.pop();
                let dst = self.result_register()?;
                let at = self.emit(|b| {
                    b.ab_int(
                        Opcode::F32Unary,
                        dst,
                        src,
                        oxide_core::bytecode::f32_unary::NEG,
                    )
                });
                self.push_result_f32(at)?;
                self.emit_drop_after_use(pc)?;
                return Ok(1);
            }
            if op == Opcode::IsUndefinedOrNull
                && self.fusible(pc + 1)
                && let I::IfTrue(target) = self.code[pc + 1]
                && !self.stack.len().checked_sub(1).is_some_and(|top| {
                    self.stack[top] == Entry::Canon
                        && !self.spilled(top)
                        && self.is_temp_borrowed(self.temp(top))
                })
            {
                let (_, [value]) = self.pop_operands::<1>()?;
                self.materialize_all()?;
                self.emit_jump(
                    |b| b.a_jump(Opcode::JUndefinedOrNull, value, 0),
                    target as usize,
                );
                return Ok(2);
            }
            let (_, [value]) = self.pop_operands::<1>()?;
            let dst = self.result_register()?;
            let at = self.emit(|b| b.ab(op, dst, value));
            self.push_result(at)?;
            self.clear_popped_borrowed_above()?;
            self.emit_drop_after_use(pc)?;
            return Ok(1);
        }
        if matches!(instruction, I::Add) {
            let tracked = self.perceus.tracked_concat_pcs.contains(&pc);
            let extra = self.concat_chain(pc, tracked);
            if extra > 0 || tracked {
                return self.concat(pc, extra, tracked);
            }
        }
        if let Some((op, immediate)) = binary(instruction) {
            self.binary(op, immediate)?;
            return Ok(1);
        }
        match *instruction {
            I::Nop => {}

            // ---- pushes ----
            I::PushI32(value) => self.stack.push(Entry::Int(value)),
            I::PushConst(index) => {
                let entry = self.pool_entry(index)?;
                self.stack.push(entry);
            }
            I::Undefined => self.stack.push(Entry::Undefined),
            I::Null => self.stack.push(Entry::Null),
            I::PushFalse => self.stack.push(Entry::Bool(false)),
            I::PushTrue => self.stack.push(Entry::Bool(true)),
            I::PushThis => self.stack.push(Entry::Reg(0)),
            I::FClosure(index) => {
                let ordinal = self
                    .child_ordinal
                    .get(index as usize)
                    .copied()
                    .filter(|&ordinal| ordinal != NO_SLOT)
                    .ok_or_else(|| LowerError::Internal("closure of a non-child".into()))?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.a_child(Opcode::MakeClosure, dst, ordinal));
                self.push_result(at)?;
            }
            I::Object => {
                if self.perceus.sroa_object_pcs.contains(&pc) {
                    self.stack.push(Entry::Undefined);
                    return Ok(1);
                }
                if let Some(sp) = self.perceus.reuse_spreads.remove(&pc) {
                    return self.lower_reuse_spread(pc, sp);
                }
                if self.perceus.reuse_literals.contains_key(&pc)
                    || self.perceus.packed_literals.contains_key(&pc)
                {
                    // Placeholder for `ReuseObjectLit` / `ReusePackedStruct` / `NewPackedStruct`
                    // lowered at its final `DefineField`.
                    self.stack.push(Entry::Undefined);
                    return Ok(1);
                }
                let tracked = u8::from(
                    self.perceus.tracked_object_pcs.contains(&pc)
                        && !self.spilled(self.stack.len()),
                );
                let literal = self.plain_literal(pc, tracked != 0)?;
                let dst = self.result_register()?;
                let at = match literal {
                    Some((count, _)) => self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::NewObjectLit,
                            dst,
                            tracked,
                            0,
                            u32::from(count),
                        ))
                    }),
                    None => {
                        let slots = self.literal_slots(pc);
                        self.emit(|b| b.a_count(Opcode::NewObject, dst, slots))
                    }
                };
                if let Some((_, last)) = literal {
                    self.literal_finishes.insert(last, at);
                }
                self.push_result(at)?;
                if tracked != 0 {
                    let temp = self.temp(self.stack.len() - 1);
                    self.unique_temps.insert(temp);
                }
            }
            I::ArrayFrom(count) => {
                if count == 0
                    && let Some(aop) = self.perceus.reuse_array_ops.remove(&pc)
                {
                    return self.lower_reuse_array_op(pc, aop);
                }
                let count = usize::from(count);
                let base = self
                    .stack
                    .len()
                    .checked_sub(count)
                    .ok_or_else(|| LowerError::Internal("symbolic stack underflow".into()))?;
                let tree = self.perceus.tree_array_pcs.contains(&pc)
                    && !self.spilled(base)
                    && (count == 0 || !self.spilled(base + count - 1));
                let tracked = (tree || self.perceus.tracked_array_pcs.contains(&pc))
                    && !self.spilled(base)
                    && (count == 0 || !self.spilled(base + count - 1));
                if !tracked
                    && count >= 2
                    && self.stack[base..]
                        .iter()
                        .all(|entry| self.constant_value(*entry).is_some())
                {
                    let first = self.pool.len() as u32;
                    self.pool.reserve(count);
                    for depth in base..self.stack.len() {
                        let value = self.constant_value(self.stack[depth]).expect("a constant");
                        self.pool.push(value);
                    }
                    self.stack.truncate(base);
                    let dst = self.result_register()?;
                    let at =
                        self.emit(|b| b.a_const_range(Opcode::NewArrayK, dst, first, count as u16));
                    self.push_result(at)?;
                    return Ok(1);
                }
                if count > 0 && self.spilled(base + count - 1) {
                    return self.array_from_slots(base).map(|()| 1);
                }
                for depth in base..self.stack.len() {
                    self.materialize(depth)?;
                    let t = self.temp(depth);
                    if self.unique_temps.remove(&t) && !tree {
                        let tr = Self::r8(t)?;
                        self.emit(|b| b.a(Opcode::EscapeReg, tr));
                    }
                }
                self.stack.truncate(base);
                let dst = self.result_register()?;
                let mode = if tree { 2u8 } else { u8::from(tracked) };
                let at = self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::NewArray,
                        dst,
                        dst,
                        mode,
                        count as u32,
                    ))
                });
                self.push_result(at)?;
                if tracked {
                    self.unique_temps.insert(self.temp(base));
                }
            }

            // ---- locals and parameters ----
            I::GetLocal(local) | I::GetLocalCheck(local) => {
                if let Some(&sroa_reg) = self.perceus.sroa_field_reads.get(&pc) {
                    self.stack.push(Entry::Reg(u32::from(sroa_reg)));
                    return Ok(2);
                }
                if let Some(aop) = self.perceus.reuse_array_ops.remove(&pc) {
                    let check = matches!(instruction, I::GetLocalCheck(_));
                    if check {
                        let reg = self.local_register(local);
                        let name = self.local_key(local)?;
                        self.check_init(reg, name)?;
                    }
                    return self.lower_reuse_array_op(pc, aop);
                }
                if let Some(aw) = self.perceus.reuse_array_withs.remove(&pc) {
                    let check = matches!(instruction, I::GetLocalCheck(_));
                    if check {
                        let reg = self.local_register(local);
                        let name = self.local_key(local)?;
                        self.check_init(reg, name)?;
                    }
                    return self.lower_reuse_array_with(pc, aw);
                }
                if let Some(src) = self.perceus.eager_move_arg_pcs.remove(&pc) {
                    let check = matches!(instruction, I::GetLocalCheck(_));
                    if check {
                        let reg = self.local_register(local);
                        let name = self.local_key(local)?;
                        self.check_init(reg, name)?;
                    }
                    self.emit_eager_move_or_borrow(src, true)?;
                    return Ok(1);
                }
                if let Some(src) = self.perceus.eager_borrow_arg_pcs.remove(&pc) {
                    let check = matches!(instruction, I::GetLocalCheck(_));
                    if check {
                        let reg = self.local_register(local);
                        let name = self.local_key(local)?;
                        self.check_init(reg, name)?;
                    }
                    self.emit_eager_move_or_borrow(src, false)?;
                    return Ok(1);
                }
                let check = matches!(instruction, I::GetLocalCheck(_));
                self.get_local(local, check)?;
                if self.perceus.escape_local_at_get.contains(&pc) {
                    let r = Self::r8(self.local_register(local))?;
                    self.emit(|b| b.a(Opcode::EscapeReg, r));
                }
            }
            I::PutLocal(local) | I::InitializeLocal(local) => {
                if self.perceus.sroa_put_pcs.contains(&pc) {
                    let _ = self.pop()?;
                    return Ok(1);
                }
                self.put_local(local, false, false)?
            }
            I::SetLocal(local) => self.put_local(local, true, false)?,
            I::PutLocalCheck(local) => self.put_local(local, false, true)?,
            I::SetLocalCheck(local) => self.put_local(local, true, true)?,
            I::SetLocalUninitialized(local) => {
                let register = self.local_register(local);
                self.spill_aliases(register)?;
                self.checked.remove(&register);
                // QuickJS's `set_loc_uninitialized` resets the slot a closure
                // may already hold (a hoisted function's capture); a fresh
                // binding comes from `close_loc`.
                if self.captured_locals[local as usize] {
                    self.on_local(register, true, false, |b, a| b.a(Opcode::ClearCell, a))?;
                } else {
                    if self.perceus.tracked_locals.contains(&local) && !Self::is_wide(register) {
                        let reg = Self::r8(register)?;
                        self.emit(|b| b.a(Opcode::DropReg, reg));
                    }
                    self.on_local(register, false, true, |b, a| b.a(Opcode::LoadEmpty, a))?;
                }
            }
            I::CloseLocal(local) => {
                if self.captured_locals[local as usize] {
                    let register = self.local_register(local);
                    self.on_local(register, true, true, |b, a| b.a(Opcode::CloseCell, a))?;
                }
            }
            I::GetArg(argument) => {
                if argument == 0
                    && let Some((arg_pc, put_pc, local)) = self.perceus.move_param0_to_local
                    && arg_pc == pc
                {
                    let reg = self.local_register(local);
                    let dst_reg = Self::r8(reg)?;
                    self.emit(|b| b.ab(Opcode::MoveUnique, dst_reg, 1));
                    self.checked.insert(reg);
                    return Ok(put_pc - pc + 1);
                }
                if let Some(aop) = self.perceus.reuse_array_ops.remove(&pc) {
                    return self.lower_reuse_array_op(pc, aop);
                }
                if let Some(aw) = self.perceus.reuse_array_withs.remove(&pc) {
                    return self.lower_reuse_array_with(pc, aw);
                }
                if let Some(src) = self.perceus.eager_move_arg_pcs.remove(&pc) {
                    self.emit_eager_move_or_borrow(src, true)?;
                    return Ok(1);
                }
                if let Some(src) = self.perceus.eager_borrow_arg_pcs.remove(&pc) {
                    self.emit_eager_move_or_borrow(src, false)?;
                    return Ok(1);
                }
                let register = self.argument_register(argument);
                if self.captured_arguments[argument as usize] {
                    self.load_cell(register)?;
                } else {
                    if argument == 0 && self.perceus.escape_param0_at_get_arg.contains(&pc) {
                        self.emit(|b| b.a(Opcode::EscapeReg, 1));
                    }
                    self.stack.push(if self.is_f32_reg(register) {
                        Entry::F32Reg(register)
                    } else {
                        Entry::Reg(register)
                    });
                }
            }
            I::PutArg(argument) | I::SetArg(argument) => {
                let keep = matches!(instruction, I::SetArg(_));
                let register = self.argument_register(argument);
                let captured = self.captured_arguments[argument as usize];
                self.store(register, captured, keep)?;
            }

            // ---- captured bindings of enclosing functions ----
            I::GetVarRef(closure) => {
                self.load_captured(closure)?;
                let depth = self.stack.len() - 1;
                if depth < 64 && self.f32_array_closures.contains(&closure) {
                    self.f32_array_depths |= 1u64 << depth;
                }
            }
            I::GetVarRefCheck(closure) => {
                self.load_captured(closure)?;
                if self.checked.insert(CAPTURE_BIT | u32::from(closure)) {
                    let name = self.closure_key(closure)?;
                    let value = self.operand(self.stack.len() - 1)?;
                    self.emit(|b| b.a_key(Opcode::CheckInit, value, name));
                }
                let depth = self.stack.len() - 1;
                if depth < 64 && self.f32_array_closures.contains(&closure) {
                    self.f32_array_depths |= 1u64 << depth;
                }
            }
            I::PutVarRef(closure) | I::InitializeVarRef(closure) => {
                self.store_captured(closure, false)?
            }
            I::SetVarRef(closure) => self.store_captured(closure, true)?,
            I::PutVarRefCheck(closure) => {
                self.check_captured_init(closure)?;
                self.store_captured(closure, false)?;
            }

            // ---- globals ----
            I::GetVar(closure) => {
                self.global_read(Opcode::GetGlobal, closure)?;
                let depth = self.stack.len() - 1;
                if depth < 64 && self.f32_array_closures.contains(&closure) {
                    self.f32_array_depths |= 1u64 << depth;
                }
            }
            I::GetVarUndef(closure) => self.global_read(Opcode::GetGlobalOrUndefined, closure)?,
            I::DeleteVar(closure) => self.global_read(Opcode::DeleteGlobal, closure)?,
            I::PutVar(closure) => self.global_write(Opcode::SetGlobal, closure)?,
            I::PutVarInit(closure) => self.global_write(Opcode::DefineGlobal, closure)?,

            // ---- properties ----
            I::GetField(name) => {
                let key = self.name_key(name)?;
                let (base_depth, [object]) = self.pop_operands::<1>()?;
                let obj_produces_borrow = self.reg_produces_borrowed_field(u32::from(object));
                let dst = self.result_register()?;
                let mut is_prim_slot = false;
                let at = if let Some(&(slot_idx, is_prim)) = self.perceus.packed_get_slots.get(&pc)
                {
                    is_prim_slot = is_prim;
                    let c = slot_idx | if is_prim { 0x80 } else { 0 };
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::GetPackedSlot,
                            dst,
                            object,
                            c,
                            key.raw(),
                        ))
                    })
                } else {
                    self.emit(|b| b.ab_key(Opcode::GetField, dst, object, key))
                };
                self.push_result(at)?;
                if self.perceus.escape_after_read_pcs.contains(&pc) {
                    self.emit(|b| b.a(Opcode::EscapeReg, dst));
                    self.last_dest = None;
                } else if obj_produces_borrow && !is_prim_slot && !self.spilled(base_depth) {
                    self.borrowed_temps.insert(self.temp(base_depth));
                }
                self.emit_drop_after_use(pc)?;
            }
            I::GetField2(name) => {
                let key = self.name_key(name)?;
                let object = self.operand(self.stack.len() - 1)?;
                let obj_produces_borrow = self.reg_produces_borrowed_field(u32::from(object));
                let out_depth = self.stack.len();
                let dst = self.result_register()?;
                let mut is_prim_slot = false;
                let at = if let Some(&(slot_idx, is_prim)) = self.perceus.packed_get_slots.get(&pc)
                {
                    is_prim_slot = is_prim;
                    let c = slot_idx | if is_prim { 0x80 } else { 0 };
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::GetPackedSlot,
                            dst,
                            object,
                            c,
                            key.raw(),
                        ))
                    })
                } else {
                    self.emit(|b| b.ab_key(Opcode::GetField, dst, object, key))
                };
                self.push_result(at)?;
                if self.perceus.escape_after_read_pcs.contains(&pc) {
                    self.emit(|b| b.a(Opcode::EscapeReg, dst));
                    self.last_dest = None;
                } else if obj_produces_borrow && !is_prim_slot && !self.spilled(out_depth) {
                    self.borrowed_temps.insert(self.temp(out_depth));
                }
            }
            I::GetArrayEl => {
                #[cfg(feature = "f32")]
                {
                    let top = self.stack.len();
                    if top >= 2 && !self.spilled(top - 1) && self.is_f32_array_at(top - 2) {
                        let (_, [object, key]) = self.pop_operands::<2>()?;
                        let dst = self.result_register()?;
                        let at = self.emit(|b| b.abc(Opcode::GetF32Elem, dst, object, key));
                        self.push_result_f32(at)?;
                        self.clear_popped_borrowed_above()?;
                        self.emit_drop_after_use(pc)?;
                        return Ok(1);
                    }
                }
                let (base_depth, [object, key]) = self.pop_operands::<2>()?;
                let obj_produces_borrow = self.reg_produces_borrowed_field(u32::from(object));
                let dst = self.result_register()?;
                let at = self.emit(|b| b.abc(Opcode::GetElem, dst, object, key));
                if self.fusible(pc) {
                    self.builder.hint_increment_element();
                }
                self.push_result(at)?;
                self.clear_popped_borrowed_above()?;
                if self.perceus.escape_after_read_pcs.contains(&pc) {
                    self.emit(|b| b.a(Opcode::EscapeReg, dst));
                    self.last_dest = None;
                } else if obj_produces_borrow && !self.spilled(base_depth) {
                    self.borrowed_temps.insert(self.temp(base_depth));
                }
                self.emit_drop_after_use(pc)?;
            }
            I::GetArrayEl2 => {
                let (_, [key]) = self.pop_operands::<1>()?;
                let object = self.operand(self.stack.len() - 1)?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.abc(Opcode::GetElem, dst, object, key));
                self.push_result(at)?;
            }
            I::GetArrayEl3 => {
                let (_, [raw]) = self.pop_operands::<1>()?;
                let object = self.operand(self.stack.len() - 1)?;
                let converted = self.result_register()?;
                let at = self.emit(|b| b.abc(Opcode::ToPropertyKeyOf, converted, raw, object));
                self.push_result(at)?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.abc(Opcode::GetElem, dst, object, converted));
                self.push_result(at)?;
            }
            I::PutField(name) => {
                let key = self.name_key(name)?;
                let (_, [object, value]) = self.pop_operands::<2>()?;
                if object == 0 {
                    self.this_keys.insert(key.raw());
                }
                if let Some(&slot_idx) = self.perceus.packed_set_slots.get(&pc) {
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::SetPackedSlot,
                            object,
                            value,
                            slot_idx,
                            key.raw(),
                        ))
                    });
                } else {
                    self.emit(|b| b.ab_key(Opcode::SetField, object, value, key));
                }
                self.emit_drop_after_use(pc)?;
            }
            I::PutArrayEl => {
                #[cfg(feature = "f32")]
                {
                    let top = self.stack.len();
                    if self.has_ts_f32
                        && top >= 3
                        && !self.spilled(top - 1)
                        && (self.is_f32_entry(self.stack[top - 1])
                            || (self.is_f32_array_at(top - 3)
                                && self.is_safe_f32_partner(self.stack[top - 1], true)))
                    {
                        let object = self.operand(top - 3)?;
                        let key = self.operand(top - 2)?;
                        let val = self.operand_f32(top - 1)?;
                        self.stack.truncate(top - 3);
                        self.emit(|b| b.abc(Opcode::SetF32Elem, object, key, val));
                        self.emit_drop_after_use(pc)?;
                        return Ok(1);
                    }
                }
                let (base, [object, key, value]) = self.pop_operands::<3>()?;
                if !self.spilled(base + 2) && self.unique_temps.remove(&self.temp(base + 2)) {
                    self.emit(|b| b.a(Opcode::EscapeReg, value));
                }
                self.emit(|b| b.abc(Opcode::SetElem, object, key, value));
                self.emit_drop_after_use(pc)?;
            }
            I::DefineField(name) => {
                if let Some(&sroa_reg) = self.perceus.sroa_field_writes.get(&pc) {
                    let (val_depth, entry) = self.pop()?;
                    if entry == Entry::Canon {
                        let src_temp = self.temp(val_depth);
                        if self.unique_temps.remove(&src_temp) {
                            let sr = Self::r8(src_temp)?;
                            self.emit(|b| b.a(Opcode::EscapeReg, sr));
                        }
                        self.mov(u32::from(sroa_reg), src_temp)?;
                    } else {
                        self.copy_popped_boxed(u32::from(sroa_reg), val_depth, entry)?;
                    }
                    self.last_dest = None;
                    return Ok(1);
                }
                if let Some(&(obj_pc, field_idx)) = self.perceus.packed_prefix_fields.get(&pc) {
                    let pl = &self.perceus.packed_literals[&obj_pc];
                    let tracked_mode = pl.tracked_mode;
                    let park_offset = pl.park_offset;
                    let packed_park_base = self.packed_park_base();
                    let dst_temp = packed_park_base + park_offset + field_idx as u32;
                    let (val_depth, entry) = self.pop()?;
                    if entry == Entry::Canon {
                        let src_temp = self.temp(val_depth);
                        if self.unique_temps.remove(&src_temp) {
                            if tracked_mode == 2 {
                                let (dr, sr) = (Self::r8(dst_temp)?, Self::r8(src_temp)?);
                                self.emit(|b| b.ab(Opcode::MoveUnique, dr, sr));
                            } else {
                                let sr = Self::r8(src_temp)?;
                                self.emit(|b| b.a(Opcode::EscapeReg, sr));
                                self.mov(dst_temp, src_temp)?;
                            }
                        } else {
                            self.mov(dst_temp, src_temp)?;
                        }
                    } else {
                        self.copy_popped_boxed(dst_temp, val_depth, entry)?;
                    }
                    self.last_dest = None;
                    return Ok(1);
                }
                if let Some(&obj_pc) = self.perceus.packed_final_fields.get(&pc) {
                    let pl = self.perceus.packed_literals[&obj_pc].clone();
                    let count = pl.field_pcs.len();
                    let packed_park_base = self.packed_park_base();
                    let last_dst = packed_park_base + pl.park_offset + (count as u32 - 1);
                    let (val_depth, entry) = self.pop()?;
                    if entry == Entry::Canon {
                        let src_temp = self.temp(val_depth);
                        if self.unique_temps.remove(&src_temp) {
                            if pl.tracked_mode == 2 {
                                let (dr, sr) = (Self::r8(last_dst)?, Self::r8(src_temp)?);
                                self.emit(|b| b.ab(Opcode::MoveUnique, dr, sr));
                            } else {
                                let sr = Self::r8(src_temp)?;
                                self.emit(|b| b.a(Opcode::EscapeReg, sr));
                                self.mov(last_dst, src_temp)?;
                            }
                        } else {
                            self.mov(last_dst, src_temp)?;
                        }
                    } else {
                        self.copy_popped_boxed(last_dst, val_depth, entry)?;
                    }
                    let base = self.stack.len() - 1;
                    let out_temp = self.temp(base);
                    let out_reg = Self::r8(out_temp)?;
                    let vals_base_reg = Self::r8(packed_park_base + pl.park_offset)?;
                    let local_schema = self.local_packed_schema(pl.schema_idx);
                    let at = self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::NewPackedStruct,
                            out_reg,
                            vals_base_reg,
                            pl.tracked_mode,
                            u32::from(local_schema),
                        ))
                    });
                    self.stack[base] = Entry::Canon;
                    self.last_dest = Some((at, out_temp));
                    if pl.tracked_mode != 0 {
                        self.unique_temps.insert(out_temp);
                    }
                    return Ok(1);
                }
                if let Some(&(obj_pc, field_idx)) = self.perceus.reuse_prefix_fields.get(&pc) {
                    let count = self.perceus.reuse_literals[&obj_pc].keys.len();
                    let (val_depth, entry) = self.pop()?;
                    let base = self.stack.len() - 1;
                    let dst_temp = if count == 2 {
                        self.temp(base)
                    } else {
                        self.reuse_park_base() + field_idx as u32
                    };
                    if entry == Entry::Canon {
                        let src_temp = self.temp(val_depth);
                        if self.unique_temps.remove(&src_temp) {
                            let sr = Self::r8(src_temp)?;
                            self.emit(|b| b.a(Opcode::EscapeReg, sr));
                        }
                        self.mov(dst_temp, src_temp)?;
                    } else {
                        self.copy_popped_boxed(dst_temp, val_depth, entry)?;
                    }
                    if count == 2 {
                        self.stack[base] = Entry::Canon;
                    }
                    self.last_dest = None;
                    return Ok(1);
                }
                if let Some(&obj_pc) = self.perceus.reuse_final_fields.get(&pc) {
                    let rp = self.perceus.reuse_literals[&obj_pc].clone();
                    let count = rp.keys.len();
                    let val_depth = self.stack.len() - 1;
                    let base = val_depth - 1;
                    let vals_base_reg = if count == 1 {
                        let (_, entry) = self.pop()?;
                        let base_temp = self.temp(base);
                        if entry == Entry::Canon {
                            let src_temp = self.temp(val_depth);
                            if self.unique_temps.remove(&src_temp) {
                                let sr = Self::r8(src_temp)?;
                                self.emit(|b| b.a(Opcode::EscapeReg, sr));
                            }
                            self.mov(base_temp, src_temp)?;
                        } else {
                            self.copy_popped_boxed(base_temp, val_depth, entry)?;
                        }
                        self.max_scratch = self.max_scratch.max((base + 1) as u32);
                        Self::r8(base_temp)?
                    } else if count == 2 {
                        self.materialize(val_depth)?;
                        for d in [base, val_depth] {
                            let t = self.temp(d);
                            if self.unique_temps.remove(&t) {
                                let tr = Self::r8(t)?;
                                self.emit(|b| b.a(Opcode::EscapeReg, tr));
                            }
                        }
                        self.stack.pop();
                        Self::r8(self.temp(base))?
                    } else {
                        let (_, entry) = self.pop()?;
                        let park_base = self.reuse_park_base();
                        let last_dst = park_base + (count as u32 - 1);
                        if entry == Entry::Canon {
                            let src_temp = self.temp(val_depth);
                            if self.unique_temps.remove(&src_temp) {
                                let sr = Self::r8(src_temp)?;
                                self.emit(|b| b.a(Opcode::EscapeReg, sr));
                            }
                            self.mov(last_dst, src_temp)?;
                        } else {
                            self.copy_popped_boxed(last_dst, val_depth, entry)?;
                        }
                        Self::r8(park_base)?
                    };
                    let cand_reg = match rp.candidate {
                        ReuseCandidate::Param0 => 1u8,
                        ReuseCandidate::Local(l) => Self::r8(self.local_register(l))?,
                    };
                    if let Some(&(schema_idx, tree_mode)) =
                        self.perceus.reuse_packed_schemas.get(&obj_pc)
                    {
                        let local_schema = self.local_packed_schema(schema_idx);
                        let c_flags =
                            u8::from(tree_mode) | (u8::from(self.perceus.unit_perceus_unique) << 1);
                        self.emit(|b| {
                            b.raw(oxide_core::Insn::new(
                                Opcode::ReusePackedStruct,
                                vals_base_reg,
                                cand_reg,
                                c_flags,
                                u32::from(local_schema),
                            ))
                        });
                    } else {
                        let pool_start = self.pool.len() as u32;
                        for key_const in rp.keys {
                            let PrimitiveValue::String(s) = self.function.constants()
                                [key_const as usize]
                                .as_primitive()
                                .ok_or_else(|| {
                                    LowerError::Internal("reuse key not primitive".into())
                                })?
                            else {
                                return Err(LowerError::Internal("reuse key not string".into()));
                            };
                            let atom_val = self.atom_value(s)?;
                            self.pool.push(atom_val);
                        }
                        let tree_bit = if rp.candidate == ReuseCandidate::Param0
                            && (self.perceus.unit_perceus_flags
                                & oxide_core::bytecode::perceus_flags::TREE_PARAM0)
                                != 0
                        {
                            REUSE_TREE_FLAG
                        } else {
                            0
                        };
                        let packed =
                            (pool_start & REUSE_POOL_MASK) | tree_bit | ((count as u32) << 24);
                        self.emit(|b| {
                            b.ab_int(
                                Opcode::ReuseObjectLit,
                                vals_base_reg,
                                cand_reg,
                                packed as i32,
                            )
                        });
                    }
                    if count > 2 {
                        let out_reg = Self::r8(self.temp(base))?;
                        self.emit(|b| b.ab(Opcode::MoveUnique, out_reg, vals_base_reg));
                    }
                    self.stack[base] = Entry::Canon;
                    self.unique_temps.insert(self.temp(base));
                    self.last_dest = None;
                    return Ok(1);
                }
                let key = self.name_key(name)?;
                let (val_depth, [value]) = self.pop_operands::<1>()?;
                let is_unique_val = self.unique_temps.remove(&self.temp(val_depth));
                let transfer_child = is_unique_val
                    && self.perceus.owned_child_init_pcs.contains(&pc)
                    && self.literal_field_slots.contains_key(&pc);
                if is_unique_val && !transfer_child {
                    self.emit(|b| b.a(Opcode::EscapeReg, value));
                }
                let object = self.operand(self.stack.len() - 1)?;
                if let Some(&slot) = self.literal_field_slots.get(&pc) {
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::InitField,
                            object,
                            value,
                            slot as u8,
                            key.raw(),
                        ))
                    });
                    if transfer_child {
                        self.emit(|b| b.a(Opcode::LoadUndefined, value));
                    }
                    if let Some(&creator) = self.literal_finishes.get(&pc) {
                        self.emit(|b| b.a_int(Opcode::FinishObjectLit, object, creator as i32));
                    }
                } else {
                    self.emit(|b| b.ab_key(Opcode::DefineField, object, value, key));
                }
            }
            I::DefineArrayEl => {
                let (val_depth, [value]) = self.pop_operands::<1>()?;
                if !self.spilled(val_depth) && self.unique_temps.remove(&self.temp(val_depth)) {
                    self.emit(|b| b.a(Opcode::EscapeReg, value));
                }
                let index = self.operand(self.stack.len() - 1)?;
                let object = self.operand(self.stack.len() - 2)?;
                self.emit(|b| b.abc(Opcode::DefineElem, object, index, value));
            }
            I::DefineMethod {
                key,
                kind,
                enumerable,
            } => {
                let key = self.name_key(key)?;
                let (_, [function]) = self.pop_operands::<1>()?;
                let object = self.operand(self.stack.len() - 1)?;
                let flags = method_flags(kind, enumerable);
                self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::DefineMethod,
                        object,
                        function,
                        flags as u8,
                        key.raw(),
                    ))
                });
            }
            I::DefineMethodComputed { kind, enumerable } => {
                let (_, [key, function]) = self.pop_operands::<2>()?;
                let object = self.operand(self.stack.len() - 1)?;
                let flags = method_flags(kind, enumerable);
                self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::DefineMethodComputed,
                        object,
                        key,
                        function,
                        flags,
                    ))
                });
            }
            I::DefineFieldComputed => {
                let (_, [key, value]) = self.pop_operands::<2>()?;
                let object = self.operand(self.stack.len() - 1)?;
                self.emit(|b| b.abc(Opcode::DefineElem, object, key, value));
            }
            I::SetName(_)
                if pc > 0
                    && matches!(self.code[pc - 1],
                        I::FClosure(child)
                            if self.named_children.get(child as usize) == Some(&true)) => {}
            I::SetName(name) => {
                let entry = self.pool_entry(name)?;
                let scratch = self.scratch()?;
                self.load(u32::from(scratch), entry)?;
                let function = self.operand(self.stack.len() - 1)?;
                self.emit(|b| b.ab(Opcode::SetFunctionName, function, scratch));
            }
            I::SetNameComputed => {
                let function = self.operand(self.stack.len() - 1)?;
                let key = self.operand(self.stack.len() - 2)?;
                self.emit(|b| b.ab(Opcode::SetFunctionName, function, key));
            }
            I::Delete => {
                let (_, [object, key]) = self.pop_operands::<2>()?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.abc(Opcode::DeleteElem, dst, object, key));
                self.push_result(at)?;
            }

            // ---- updates ----
            I::PostInc | I::PostDec => {
                let op = if matches!(instruction, I::PostInc) {
                    Opcode::Inc
                } else {
                    Opcode::Dec
                };
                // `x++` as a statement: the old value is stored nowhere and
                // dropped, and `Inc` converts its operand itself, so the
                // update is one instruction once the store retargets it.
                if self.fusible(pc + 1)
                    && self.fusible(pc + 2)
                    && matches!(
                        self.code[pc + 1],
                        I::PutLocal(_) | I::PutLocalCheck(_) | I::PutArg(_)
                    )
                    && matches!(self.code[pc + 2], I::Drop)
                {
                    let (_, [value]) = self.pop_operands::<1>()?;
                    let new = self.result_register()?;
                    let at = self.emit(|b| b.ab(op, new, value));
                    self.push_result(at)?;
                    self.pc = pc + 1;
                    self.instruction(pc + 1)?;
                    return Ok(3);
                }
                let (_, [value]) = self.pop_operands::<1>()?;
                let old = self.result_register()?;
                let at = self.emit(|b| b.ab(Opcode::ToNumeric, old, value));
                self.push_result(at)?;
                let new = self.result_register()?;
                let at = self.emit(|b| b.ab(op, new, old));
                self.push_result(at)?;
            }

            // ---- stack shuffles ----
            I::Drop => {
                let (depth, entry) = self.pop()?;
                if entry == Entry::Canon && !self.spilled(depth) {
                    let t = self.temp(depth);
                    let was_borrowed =
                        self.borrowed_temps.remove(&t) || self.param_borrowed_temps.remove(&t);
                    if self.unique_temps.remove(&t) {
                        let r = Self::r8(t)?;
                        self.emit(|b| b.a(Opcode::DropReg, r));
                    } else if was_borrowed || self.perceus.clear_temp_at_drop.contains(&pc) {
                        let r = Self::r8(t)?;
                        self.emit(|b| b.a(Opcode::LoadUndefined, r));
                    }
                }
                self.emit_drop_after_use(pc)?;
            }
            I::Nip => self.permute(2, &[1])?,
            I::Swap => self.permute(2, &[1, 0])?,
            I::Dup => self.permute(1, &[0, 0])?,
            I::Dup1 => self.permute(2, &[0, 0, 1])?,
            I::Dup3 => self.permute(3, &[0, 1, 2, 0, 1, 2])?,
            I::Insert2 => self.permute(2, &[1, 0, 1])?,
            // `o[k] = v` as a statement: the copy of `v` kept as the
            // assignment's value is dropped right after the store, so the
            // store takes the three operands where they are.
            I::Insert3
                if self.fusible(pc + 1)
                    && self.fusible(pc + 2)
                    && matches!(self.code[pc + 1], I::PutArrayEl)
                    && matches!(self.code[pc + 2], I::Drop) =>
            {
                self.pc = pc + 1;
                self.instruction(pc + 1)?;
                return Ok(3);
            }
            I::Insert3 => self.permute(3, &[2, 0, 1, 2])?,
            I::Insert4 => self.permute(4, &[3, 0, 1, 2, 3])?,
            I::Perm3 => self.permute(3, &[1, 0, 2])?,
            I::Perm4 => self.permute(4, &[2, 0, 1, 3])?,
            I::Perm5 => self.permute(5, &[3, 0, 1, 2, 4])?,
            I::Rot4Left => self.permute(4, &[1, 2, 3, 0])?,

            // ---- control ----
            I::Goto(target) => {
                if let Some(&source) = self.perceus.borrow_temp_at_goto.get(&pc)
                    && let Some(depth) = self.stack.len().checked_sub(1)
                    && !self.spilled(depth)
                {
                    let src_reg = self.perceus_source_reg(source)?;
                    let dst_reg = Self::r8(self.temp(depth))?;
                    self.max_scratch = self.max_scratch.max((depth + 1) as u32);
                    self.emit(|b| b.ab(Opcode::BorrowReg, dst_reg, src_reg));
                    self.stack[depth] = Entry::Canon;
                }
                self.materialize_all()?;
                // A jump over unreachable code only is a fallthrough.
                let target = target as usize;
                let skipped = pc + 1..target;
                if target <= pc && self.invert_back_edge(pc, target) {
                    // The loop's test repeated at its back edge.
                } else if target <= pc
                    || skipped.clone().any(|at| self.analysis.depth[at].is_some())
                {
                    self.emit_jump(|b| b.jump(Opcode::Jmp, 0), target);
                }
            }
            I::IfFalse(target) | I::IfTrue(target) => {
                let mut op = if matches!(instruction, I::IfTrue(_)) {
                    Opcode::JTrue
                } else {
                    Opcode::JFalse
                };
                let (cond_depth, [condition]) = self.pop_operands::<1>()?;
                if !self.spilled(cond_depth) {
                    let cond_temp = self.temp(cond_depth);
                    if u32::from(condition) == cond_temp
                        && (self.borrowed_temps.remove(&cond_temp)
                            || self.param_borrowed_temps.remove(&cond_temp))
                    {
                        self.emit(|b| b.ab(Opcode::Not, condition, condition));
                        op = if op == Opcode::JTrue {
                            Opcode::JFalse
                        } else {
                            Opcode::JTrue
                        };
                    }
                }
                self.materialize_all()?;
                self.emit_jump(|b| b.a_jump(op, condition, 0), target as usize);
            }
            I::Catch(_) => {
                self.materialize_all()?;
                self.stack.push(Entry::Marker);
            }
            I::DropCatch => {
                let (_, entry) = self.pop()?;
                if entry != Entry::Marker {
                    return Err(LowerError::Internal("DropCatch without a marker".into()));
                }
            }
            I::NipCatch => {
                let (_, region) = self
                    .analysis
                    .chain(pc)
                    .next()
                    .ok_or_else(|| LowerError::Internal("NipCatch outside a region".into()))?;
                let marker = region.marker_depth as usize;
                let (depth, value) = self.pop()?;
                self.stack.truncate(marker);
                if matches!(value, Entry::Canon | Entry::CanonF32) {
                    self.mov(self.temp(marker), self.temp(depth))?;
                }
                self.stack.push(value);
            }
            I::Gosub(target) => {
                self.materialize_all()?;
                let dst = self.result_register()?;
                self.emit_storing_jump(|b| b.a_jump(Opcode::Gosub, dst, 0), dst, target as usize);
            }
            I::Ret => {
                let (_, [address]) = self.pop_operands::<1>()?;
                self.emit(|b| b.a(Opcode::Ret, address));
            }
            I::DropGosub => {
                self.pop()?;
            }
            I::Return => {
                let (val_depth, [value]) = self.pop_operands::<1>()?;
                self.unique_temps.remove(&self.temp(val_depth));
                if !self.perceus.clear_borrowed_before_return.is_empty() {
                    let subs = self.perceus.clear_borrowed_before_return.clone();
                    for sub in subs {
                        let reg = self.local_register(sub);
                        if !Self::is_wide(reg) {
                            let r = Self::r8(reg)?;
                            if r != value {
                                self.emit(|b| b.a(Opcode::LoadUndefined, r));
                            }
                        }
                    }
                }
                if self.perceus.drop_param0_before_return.contains(&pc) && value != 1 {
                    self.emit(|b| b.a(Opcode::DropReg, 1));
                }
                if let Some(&drop_l) = self.perceus.drop_local_before_return.get(&pc) {
                    let lr = Self::r8(self.local_register(drop_l))?;
                    if lr != value {
                        self.emit(|b| b.a(Opcode::DropReg, lr));
                    }
                }
                self.emit(|b| b.a(Opcode::Return, value));
            }
            I::Throw => {
                let (_, [value]) = self.pop_operands::<1>()?;
                self.emit(|b| b.a(Opcode::Throw, value));
            }
            I::Import => {
                let (_, [specifier, options]) = self.pop_operands::<2>()?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.abc(Opcode::ImportCall, dst, specifier, options));
                self.push_result(at)?;
            }
            I::InitializeModuleImportCollision(closure) => self.store_captured(closure, false)?,
            I::ThrowDeleteSuper => {
                let (_, _) = self.pop_operands::<3>()?;
                let message = self.static_key("unsupported reference to 'super'")?;
                self.emit(|b| b.key(Opcode::ThrowReference, message));
                self.stack.push(Entry::Undefined);
            }
            I::ThrowReadOnly(name) => {
                let key = self.name_key(name)?;
                self.emit(|b| b.key(Opcode::ThrowConstAssign, key));
            }

            // ---- arguments, rest, construction, for-in, spread and eval ----
            I::Arguments(kind) => {
                let dst = self.result_register()?;
                let mapped = i32::from(kind == ArgumentsKind::Mapped);
                let at = self.emit(|b| b.a_int(Opcode::NewArguments, dst, mapped));
                self.push_result(at)?;
            }
            I::Rest(start) => {
                let dst = self.result_register()?;
                let at = self.emit(|b| b.a_int(Opcode::Rest, dst, i32::from(start)));
                self.push_result(at)?;
            }
            I::PushNewTarget => {
                let register = self.layout.new_target.ok_or_else(|| {
                    LowerError::Internal("new.target without its register".into())
                })?;
                self.stack.push(Entry::Reg(register));
            }
            I::CheckCtor => {
                let register = self
                    .layout
                    .new_target
                    .ok_or_else(|| LowerError::Internal("CheckCtor without new.target".into()))?;
                let register = Self::r8(register)?;
                self.emit(|b| b.a(Opcode::CheckCtor, register));
            }
            I::ToObject => {
                let (_, [value]) = self.pop_operands::<1>()?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.ab(Opcode::ToObject, dst, value));
                self.push_result(at)?;
            }
            I::SetProto => {
                let (_, [value]) = self.pop_operands::<1>()?;
                let object = self.operand(self.stack.len() - 1)?;
                self.emit(|b| b.ab(Opcode::SetProto, object, value));
            }
            I::PushActiveFunction => {
                let dst = self.result_register()?;
                let at = self.emit(|b| b.a(Opcode::LoadFunction, dst));
                self.push_result(at)?;
            }
            I::PushHomeObject => {
                let dst = self.result_register()?;
                let at = self.emit(|b| b.a(Opcode::LoadHomeObject, dst));
                self.push_result(at)?;
            }
            I::RegExp(index) => {
                let slot = self.regexp_constants(index)?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.a_const(Opcode::NewRegExp, dst, slot));
                self.push_result(at)?;
            }
            I::ForInStart => {
                let (_, [source]) = self.pop_operands::<1>()?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.ab(Opcode::ForInStart, dst, source));
                self.push_result(at)?;
            }
            I::ForInNext => return self.for_in_next(pc),
            I::Append => {
                // `array index iterable -> array index`, in place.
                let base = self.stack.len() - 3;
                for depth in base..self.stack.len() {
                    self.materialize(depth)?;
                }
                let (array, index, source) = (
                    self.operand(base)?,
                    self.operand(base + 1)?,
                    self.operand(base + 2)?,
                );
                self.emit(|b| b.abc(Opcode::AppendSpread, array, index, source));
                self.written(base + 1, index)?;
                self.stack.truncate(base + 2);
            }
            I::Apply(kind) => {
                let op = match kind {
                    ApplyKind::Call => Opcode::CallSpread,
                    ApplyKind::Construct => Opcode::NewSpread,
                };
                self.call(op, 0, 3)?;
            }
            // A direct `eval` is a call of whatever `eval` resolves to, which
            // runs as indirect eval (a dropped feature).
            I::Eval { argument_count, .. } => {
                let at = self.call(Opcode::Call, argument_count, 1)?;
                self.direct_eval_sites.push(at);
            }
            I::ApplyEval { .. } => {
                // `CallSpread` takes the callee, `this` and the argument array.
                let base = self.stack.len() - 2;
                for depth in base..self.stack.len() {
                    self.materialize(depth)?;
                }
                self.mov(self.temp(base + 2), self.temp(base + 1))?;
                self.stack[base + 1] = Entry::Undefined;
                self.push_canon(1);
                self.call(Opcode::CallSpread, 0, 3)?;
            }
            // A function with a direct `eval` has no dynamic binding: the
            // eval throws before it could create one.
            I::VariableEnvironment | I::GetDynamicBinding { .. } => {
                self.stack.push(Entry::Undefined)
            }
            I::HasDynamicBinding { .. } => self.stack.push(Entry::Bool(false)),
            // Reached only past a `HasDynamicBinding`, which is false.
            I::PutDynamicBinding { .. } => {
                self.pop_operands::<1>()?;
            }
            I::DynamicEnvironmentObject(_) => self.stack.push(Entry::Undefined),
            I::DeleteDynamicBinding { .. } => self.stack.push(Entry::Bool(true)),

            // ---- iteration ----
            I::ForOfStart | I::IteratorStart => {
                let generic = i32::from(matches!(instruction, I::IteratorStart));
                let (depth, [iterable]) = self.pop_operands::<1>()?;
                let record = self.temps_window(depth, 3, 0)?;
                self.emit(|b| b.ab_int(Opcode::IterStart, record, iterable, generic));
                self.temps_written(record, depth, 0..3)?;
                self.push_canon(3);
            }
            I::ForOfNext(offset) => {
                let top = self.stack.len();
                let base = top
                    .checked_sub(3 + usize::from(offset))
                    .ok_or_else(|| LowerError::Internal("ForOfNext without a record".into()))?;
                let record = self.temps_window(base, 3, 3)?;
                let value = self.dest(top)?;
                let done = self.dest(top + 1)?;
                self.mark_record_done(record, base)?;
                self.emit(|b| b.abc(Opcode::IterNext, value, record, done));
                self.temps_written(record, base, 2..3)?;
                self.written(top, value)?;
                self.written(top + 1, done)?;
                self.push_canon(2);
            }
            I::IteratorClose => {
                let base = self.record_base(3)?;
                let record = self.temps_window(base, 3, 3)?;
                self.mark_record_done(record, base)?;
                self.emit(|b| b.a(Opcode::IterClose, record));
                self.stack.truncate(base);
            }
            I::IteratorClosePreserve | I::IteratorDropPreserve | I::IteratorDetachPreserve => {
                let region = self.innermost_iterator(pc)?;
                let value = self.operand(self.stack.len() - 1)?;
                let record = self.temps_window(region, 3, 3)?;
                if matches!(instruction, I::IteratorClosePreserve) {
                    self.mark_record_done(record, region)?;
                    self.emit(|b| b.a(Opcode::IterClose, record));
                }
                self.stack.truncate(region);
                if matches!(instruction, I::IteratorDetachPreserve) {
                    let moves = vec![
                        (self.temp(region), u32::from(value)),
                        (self.temp(region + 1), self.temp(region)),
                    ];
                    self.parallel_move(moves)?;
                    self.push_canon(2);
                } else {
                    self.mov(self.temp(region), u32::from(value))?;
                    self.push_canon(1);
                }
            }
            I::IteratorNext => {
                let top = self.stack.len();
                let value = self.operand(top - 1)?;
                let record = self.temps_window(top - 4, 3, 3)?;
                let dst = self.dest(top - 1)?;
                self.emit(|b| b.abc(Opcode::IterCallNext, dst, record, value));
                self.written(top - 1, dst)?;
                self.stack[top - 1] = Entry::Canon;
            }
            I::IteratorCall(kind) => {
                let top = self.stack.len();
                let value = self.operand(top - 1)?;
                let record = self.temps_window(top - 4, 3, 3)?;
                // The result and whether the method was missing.
                let dst = self.temps_window(top - 1, 2, 0)?;
                let kind = match kind {
                    IteratorCallKind::ReturnWithValue => 0,
                    IteratorCallKind::ThrowWithValue => 1,
                    IteratorCallKind::ReturnWithoutValue => 2,
                };
                self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::IterCall,
                        dst,
                        record,
                        value,
                        kind,
                    ))
                });
                self.temps_written(dst, top - 1, 0..2)?;
                self.stack[top - 1] = Entry::Canon;
                self.push_canon(1);
            }
            I::IteratorCheckObject => {
                let value = self.operand(self.stack.len() - 1)?;
                self.emit(|b| b.a(Opcode::IterCheckObject, value));
            }
            I::ThrowIteratorMissingThrow => {
                let message = self.static_key("iterator does not have a throw method")?;
                self.emit(|b| b.key(Opcode::ThrowType, message));
            }

            I::ForAwaitOfStart | I::AsyncIteratorStart => {
                let (depth, [iterable]) = self.pop_operands::<1>()?;
                let record = self.temps_window(depth, 3, 0)?;
                self.emit(|b| b.ab(Opcode::IterStartAsync, record, iterable));
                self.temps_written(record, depth, 0..3)?;
                self.push_canon(3);
            }
            I::ForAwaitOfNext => {
                let top = self.stack.len();
                let record = self.temps_window(top - 3, 3, 3)?;
                let dst = self.dest(top)?;
                self.mark_record_done(record, top - 3)?;
                self.emit(|b| b.ab(Opcode::IterNextRaw, dst, record));
                self.temps_written(record, top - 3, 2..3)?;
                self.written(top, dst)?;
                self.push_canon(1);
            }
            I::IteratorGetValueDone => {
                let top = self.stack.len();
                let result = self.canonical(top - 1)?;
                let record = self.temps_window(top - 4, 3, 3)?;
                let done = self.dest(top)?;
                self.mark_record_done(record, top - 4)?;
                self.emit(|b| b.abc(Opcode::IterResult, result, record, done));
                self.temps_written(record, top - 4, 2..3)?;
                self.written(top - 1, result)?;
                self.written(top, done)?;
                self.push_canon(1);
            }

            // ---- suspension ----
            I::InitialYield => {
                self.emit(|b| b.op(Opcode::InitialYield));
            }
            I::Yield | I::YieldStar | I::AsyncYieldStar => {
                let op = if matches!(instruction, I::Yield) {
                    Opcode::Yield
                } else {
                    Opcode::YieldStar
                };
                let top = self.stack.len();
                self.materialize(top - 1)?;
                // A resumption writes the value and its kind.
                let value = self.temps_window(top - 1, 2, 1)?;
                self.materialize_all()?;
                self.clear_dead_slots_before_suspend(pc)?;
                self.emit(|b| b.a(op, value));
                self.temps_written(value, top - 1, 0..2)?;
                self.push_canon(1);
            }
            I::Await => {
                let top = self.stack.len();
                let value = self.canonical(top - 1)?;
                self.materialize_all()?;
                self.clear_dead_slots_before_suspend(pc)?;
                self.emit(|b| b.a(Opcode::Await, value));
                self.written(top - 1, value)?;
                self.stack[top - 1] = Entry::Canon;
                self.last_dest = None;
            }

            // ---- classes ----
            I::DefineClass { name, has_heritage } => {
                let key = self.name_key(name)?;
                let base = self.stack.len() - 2;
                self.materialize(base)?;
                self.materialize(base + 1)?;
                let (parent, closure) = (self.operand(base)?, self.operand(base + 1)?);
                self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::MakeClass,
                        parent,
                        closure,
                        u8::from(has_heritage),
                        key.raw(),
                    ))
                });
                // The constructor and its prototype replace them.
                self.written(base, parent)?;
                self.written(base + 1, closure)?;
            }
            I::InstallClassInstanceInitializer => {
                let (_, [initializer]) = self.pop_operands::<1>()?;
                let top = self.stack.len();
                let constructor = self.operand(top - 2)?;
                let prototype = self.operand(top - 1)?;
                self.emit(|b| b.abc(Opcode::InstallFields, constructor, prototype, initializer));
            }
            I::CallClassInstanceInitializer => {
                let (_, [constructor]) = self.pop_operands::<1>()?;
                let receiver = self.operand(self.stack.len() - 1)?;
                self.emit(|b| b.ab(Opcode::InitFields, receiver, constructor));
            }
            I::RunClassStaticInitializer => {
                let (_, [initializer]) = self.pop_operands::<1>()?;
                let constructor = self.operand(self.stack.len() - 1)?;
                self.emit(|b| b.ab(Opcode::RunStaticInit, constructor, initializer));
            }
            I::CallClassStaticBlock => {
                let (_, [block]) = self.pop_operands::<1>()?;
                self.emit(|b| b.a(Opcode::CallStaticBlock, block));
            }
            I::GetSuper => {
                let (_, [home]) = self.pop_operands::<1>()?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.ab(Opcode::GetSuper, dst, home));
                self.push_result(at)?;
            }
            I::GetSuperValue | I::GetSuperValueForCall => {
                let base = self.stack.len() - 3;
                for depth in base..self.stack.len() {
                    self.materialize(depth)?;
                }
                let first = self.temps_window(base, 3, 3)?;
                let for_call = matches!(instruction, I::GetSuperValueForCall);
                let keep = if for_call { base + 1 } else { base };
                let dst = self.dest(keep)?;
                self.emit(|b| b.ab_int(Opcode::GetSuperValue, dst, first, i32::from(for_call)));
                self.written(keep, dst)?;
                self.stack.truncate(keep);
                self.stack.push(Entry::Canon);
            }
            I::PutSuperValue => {
                let base = self.stack.len() - 4;
                for depth in base..self.stack.len() {
                    self.materialize(depth)?;
                }
                let first = self.temps_window(base, 4, 4)?;
                self.emit(|b| b.a(Opcode::PutSuperValue, first));
                self.stack.truncate(base);
            }
            I::MarkSuperCall => {}
            I::ConstructSuper(argc) => {
                self.call(Opcode::New, argc, 2)?;
            }
            I::ApplySuper => {
                self.call(Opcode::NewSpread, 0, 3)?;
            }
            I::InitDerivedConstructor => {
                let new_target = self.new_target_register()?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.ab(Opcode::InitDerived, dst, new_target));
                self.push_result(at)?;
            }
            I::InitializeDerivedLocal(local) => {
                let register = self.local_register(local);
                let (_, [value]) = self.pop_operands::<1>()?;
                if self.captured_locals[local as usize] {
                    let cell = self.cell_operand(register)?;
                    self.emit(|b| b.ab(Opcode::InitThisCell, cell, value));
                } else {
                    let register = Self::r8(register)?;
                    self.spill_aliases(u32::from(register))?;
                    self.emit(|b| b.ab(Opcode::InitThis, register, value));
                }
            }
            I::InitializeDerivedVarRef(closure) => {
                let (_, [value]) = self.pop_operands::<1>()?;
                self.emit(|b| b.a_capture(Opcode::InitThisCaptured, value, u32::from(closure)));
            }
            I::ReturnDerived(local) => {
                let top = self.stack.len();
                let value = self.canonical(top - 1)?;
                self.get_local(local, false)?;
                let this = self.operand(self.stack.len() - 1)?;
                self.stack.pop();
                self.emit(|b| b.ab(Opcode::CheckDerivedReturn, value, this));
                self.stack.pop();
                self.emit(|b| b.a(Opcode::Return, value));
            }

            // ---- private names ----
            I::InitializePrivateName(local) => {
                let name = self.local_key(local)?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.a_key(Opcode::NewPrivateName, dst, name));
                self.push_result(at)?;
                self.put_local(local, false, false)?;
            }
            I::InitializePrivateMethod(local) | I::InitializePrivateAccessor(local) => {
                let top = self.stack.len();
                let home = self.operand(top - 2)?;
                let method = self.operand(top - 1)?;
                self.emit(|b| b.ab(Opcode::SetHomeObject, method, home));
                let name = self.local_key(local)?;
                let prefix = match self.function.local_definitions()[usize::from(local)].kind {
                    ClosureVariableKind::PrivateGetter
                    | ClosureVariableKind::PrivateGetterSetter => 1,
                    ClosureVariableKind::PrivateSetter => 2,
                    _ => 0,
                };
                self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::NamePrivateMethod,
                        method,
                        0,
                        prefix,
                        name.raw(),
                    ))
                });
                self.put_local(local, false, false)?;
            }
            I::GetPrivateField(source) | I::GetPrivateField2(source) => {
                let keep = matches!(instruction, I::GetPrivateField2(_));
                let kind = self.private_kind(source)?;
                self.load_private(source)?;
                let (_, [name]) = self.pop_operands::<1>()?;
                let target = self.operand(self.stack.len() - 1)?;
                if !keep {
                    self.stack.pop();
                }
                let dst = self.result_register()?;
                let op = match kind {
                    ClosureVariableKind::PrivateMethod => Opcode::GetPrivateMethod,
                    ClosureVariableKind::PrivateGetter
                    | ClosureVariableKind::PrivateGetterSetter => Opcode::CallPrivateGetter,
                    ClosureVariableKind::PrivateSetter => {
                        let message = self.static_key("private class field has no getter")?;
                        self.emit(|b| b.key(Opcode::ThrowType, message));
                        self.stack.push(Entry::Undefined);
                        return Ok(1);
                    }
                    _ => Opcode::GetPrivate,
                };
                let at = self.emit(|b| b.abc(op, dst, target, name));
                self.push_result(at)?;
            }
            I::PutPrivateField(source) | I::DefinePrivateField(source) => {
                let define = matches!(instruction, I::DefinePrivateField(_));
                let kind = self.private_kind(source)?;
                self.load_private(source)?;
                let (_, [value, name]) = self.pop_operands::<2>()?;
                let target = self.operand(self.stack.len() - 1)?;
                if !define {
                    self.stack.pop();
                }
                let op = match kind {
                    _ if define => Opcode::DefinePrivate,
                    ClosureVariableKind::PrivateSetter => Opcode::CallPrivateSetter,
                    ClosureVariableKind::PrivateField => Opcode::PutPrivate,
                    _ => {
                        let message = self.static_key("private class field is read-only")?;
                        self.emit(|b| b.key(Opcode::ThrowType, message));
                        return Ok(1);
                    }
                };
                self.emit(|b| b.abc(op, target, value, name));
            }
            I::PrivateIn(source) => {
                let kind = self.private_kind(source)?;
                self.load_private(source)?;
                let (_, [target, name]) = self.pop_operands::<2>()?;
                let dst = self.result_register()?;
                let op = if kind == ClosureVariableKind::PrivateField {
                    Opcode::PrivateIn
                } else {
                    Opcode::PrivateBrandIn
                };
                let at = self.emit(|b| b.abc(op, dst, target, name));
                self.push_result(at)?;
            }

            // ---- object spread and references ----
            I::CopyDataProperties => {
                let (_, [source]) = self.pop_operands::<1>()?;
                let target = self.operand(self.stack.len() - 1)?;
                self.emit(|b| b.ab(Opcode::CopyData, target, source));
            }
            I::CopyDataPropertiesExcluded {
                target_depth,
                source_depth,
                excluded_depth,
            } => {
                let top = self.stack.len();
                let at = |depth: u8| top - 1 - usize::from(depth);
                let target = self.operand(at(target_depth))?;
                let source = self.operand(at(source_depth))?;
                let excluded = self.operand(at(excluded_depth))?;
                self.emit(|b| b.abc(Opcode::CopyDataExcluded, target, source, excluded));
            }
            I::GlobalReference(closure) => {
                let key = self.closure_key(closure)?;
                let dst = self.result_register()?;
                let at = self.emit(|b| b.a_key(Opcode::GlobalRef, dst, key));
                self.push_result(at)?;
            }
            I::GetRefValue(name) | I::GetRefValueUndef(name) => {
                let key = self.name_key(name)?;
                let undefined = u8::from(matches!(instruction, I::GetRefValueUndef(_)));
                let environment = self.operand(self.stack.len() - 1)?;
                let dst = self.result_register()?;
                let at = self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::GetRef,
                        dst,
                        environment,
                        undefined,
                        key.raw(),
                    ))
                });
                self.push_result(at)?;
            }
            I::PutRefValue(name) => {
                let key = self.name_key(name)?;
                let (_, [environment, value]) = self.pop_operands::<2>()?;
                self.emit(|b| b.ab_key(Opcode::PutRef, environment, value, key));
            }

            // ---- calls ----
            I::Call(argc) => {
                if let Some(site) = self.perceus.perceus_calls.get(&pc).cloned() {
                    let tree_return = self.perceus.tree_return_calls.contains(&pc);
                    self.call_perceus(argc, false, &site, tree_return)?;
                    self.emit_drop_after_use(pc)?;
                } else {
                    self.call(Opcode::Call, argc, 1)?;
                }
            }
            I::CallMethod(argc) => {
                if let Some(site) = self.perceus.perceus_method_calls.get(&pc).cloned() {
                    self.call_perceus(argc, true, &site, false)?;
                    self.emit_drop_after_use(pc)?;
                } else {
                    self.call(Opcode::CallMethod, argc, 2)?;
                }
            }
            I::Construct(argc) => {
                let count = 2 + usize::from(argc);
                let tracked = self.perceus.tracked_new_pcs.contains(&pc)
                    && self.stack.len() >= count
                    && !self.spilled(self.stack.len() - 1);
                if tracked {
                    let base = self.stack.len() - count;
                    for depth in base..self.stack.len() {
                        let t = self.temp(depth);
                        if self.unique_temps.remove(&t) {
                            let tr = Self::r8(t)?;
                            self.emit(|b| b.a(Opcode::EscapeReg, tr));
                        }
                    }
                    self.call(Opcode::NewPerceus, argc, 2)?;
                    self.unique_temps.insert(self.temp(base));
                } else {
                    self.call(Opcode::New, argc, 2)?;
                }
            }

            _ => return Err(unsupported_instruction(instruction)),
        }
        Ok(1)
    }

    fn emit_drop_after_use(&mut self, pc: usize) -> Result<(), LowerError> {
        if let Some(&drop_local) = self.perceus.drop_after_use.get(&pc) {
            let reg = Self::r8(self.local_register(drop_local))?;
            self.emit(|b| b.a(Opcode::DropReg, reg));
            self.last_dest = None;
        }
        Ok(())
    }

    fn compare(&mut self, compare: Compare, pc: usize) -> Result<usize, LowerError> {
        let top = self.stack.len();
        let has_borrowed_temp_op = top >= 2
            && [top - 2, top - 1].into_iter().any(|d| {
                self.stack[d] == Entry::Canon
                    && !self.spilled(d)
                    && self.is_temp_borrowed(self.temp(d))
            });
        let branch = if !has_borrowed_temp_op
            && self.fusible(pc + 1)
            && !self.perceus.drop_after_use.contains_key(&pc)
        {
            match self.code[pc + 1] {
                Instruction::IfTrue(target) => Some((true, target as usize)),
                Instruction::IfFalse(target) => Some((false, target as usize)),
                _ => None,
            }
        } else {
            None
        };
        #[cfg(feature = "f32")]
        if self.has_ts_f32 && top >= 2 && !self.spilled(top - 1) {
            let (l_ent, r_ent) = (self.stack[top - 2], self.stack[top - 1]);
            if (self.is_f32_entry(l_ent) && self.is_safe_f32_partner(r_ent, false))
                || (self.is_f32_entry(r_ent) && self.is_safe_f32_partner(l_ent, false))
            {
                let left = self.operand_f32(top - 2)?;
                let right = self.operand_f32(top - 1)?;
                self.stack.truncate(top - 2);
                if let Some((taken_when, target)) = branch {
                    self.materialize_all()?;
                    let mask = compare.jump_mask_f32(taken_when);
                    self.emit_jump(
                        |b| b.raw(oxide_core::Insn::new(Opcode::JCmpF32, left, right, mask, 0)),
                        target,
                    );
                    return Ok(2);
                }
                let dst = self.result_register()?;
                let mask = i32::from(compare.mask_f32());
                let at = self.emit(|b| b.abc_int(Opcode::F32Cmp, dst, left, right, mask));
                self.push_result(at)?;
                self.emit_drop_after_use(pc)?;
                return Ok(1);
            }
        }
        let Some((taken_when, target)) = branch else {
            let (_, [left, right]) = self.pop_operands::<2>()?;
            let dst = self.result_register()?;
            let at = self.emit(|b| b.abc(compare.value(), dst, left, right));
            self.push_result(at)?;
            self.clear_popped_borrowed_above()?;
            self.emit_drop_after_use(pc)?;
            return Ok(1);
        };
        let short = |entry: Entry| match entry {
            Entry::Int(value) => i16::try_from(value).ok(),
            _ => None,
        };
        let (left, right) = (self.stack[top - 2], self.stack[top - 1]);
        // Order of evaluation is unaffected: a constant operand converts
        // without side effects, so `k < x` may become `x > k`.
        let (compare, register_depth, immediate) = match (short(left), short(right)) {
            (_, Some(value)) => (compare, top - 2, Some(value)),
            (Some(value), None) => (compare.mirrored(), top - 1, Some(value)),
            (None, None) => (compare, top - 2, None),
        };
        if let Some(value) = immediate {
            let register = self.operand(register_depth)?;
            self.stack.truncate(top - 2);
            self.materialize_all()?;
            let op = compare.jump(taken_when, true);
            self.emit_jump(|b| b.a_short_jump(op, register, value, 0), target);
        } else {
            let (_, [left, right]) = self.pop_operands::<2>()?;
            self.materialize_all()?;
            let op = compare.jump(taken_when, false);
            self.emit_jump(|b| b.ab_jump(op, left, right, 0), target);
        }
        Ok(2)
    }

    /// How many more operands the `Add` at `pc` starts a chain of string
    /// concatenations over: pushes of a primitive constant, each followed by
    /// an `Add`. A constant converts without side effects and cannot throw,
    /// so every conversion that can run code or throw is the first `Add`'s
    /// and is reported at its position, as it is without the chain. Zero
    /// unless one of the first two operands is a string constant, so that
    /// every `+` of the chain concatenates.
    fn concat_chain(&self, pc: usize, tracked: bool) -> usize {
        let top = self.stack.len();
        // The operands sit in their own temporaries, which the deepest
        // stack of the function already has; past the window the chain is
        // left as `Add`s.
        if self.layout.temp_registers != u32::MAX {
            return 0;
        }
        let room = if tracked {
            (255usize.saturating_sub(self.temp_base as usize)).saturating_sub(top)
        } else {
            (self.analysis.max_depth as usize).saturating_sub(top)
        };
        let string = |entry: Entry| match entry {
            Entry::Const(slot) => self.pool[slot as usize].as_string().is_some(),
            _ => false,
        };
        if top < 2 || (!tracked && !(string(self.stack[top - 2]) || string(self.stack[top - 1]))) {
            return 0;
        }
        let plain = |instruction: &Instruction| match *instruction {
            Instruction::PushI32(_) => true,
            Instruction::PushConst(index) => self
                .function
                .constants()
                .get(index as usize)
                .is_some_and(|constant| constant.as_primitive().is_some()),
            _ => false,
        };
        let mut extra = 0;
        let mut at = pc + 1;
        while extra < room.min(CONCAT_OPERANDS - 2)
            && self.fusible(at)
            && self.fusible(at + 1)
            && plain(&self.code[at])
            && matches!(self.code[at + 1], Instruction::Add)
        {
            extra += 1;
            at += 2;
        }
        extra
    }

    /// Lowers the `Add` at `pc` and the `extra` pushes and `Add`s after it
    /// as one `ConcatN`.
    fn concat(&mut self, pc: usize, extra: usize, tracked: bool) -> Result<usize, LowerError> {
        for index in 0..extra {
            self.pc = pc + 1 + 2 * index;
            self.instruction(self.pc)?;
        }
        self.pc = pc;
        let count = extra + 2;
        let base = self.stack.len() - count;
        for depth in base..self.stack.len() {
            self.materialize(depth)?;
            let t = self.temp(depth);
            if self.unique_temps.remove(&t) {
                let tr = Self::r8(t)?;
                self.emit(|b| b.a(Opcode::EscapeReg, tr));
            }
        }
        let first = Self::r8(self.temp(base))?;
        self.stack.truncate(base);
        let dst = self.result_register()?;
        let at = self.emit(|b| {
            b.raw(oxide_core::Insn::new(
                Opcode::ConcatN,
                dst,
                first,
                u8::from(tracked),
                count as u32,
            ))
        });
        self.push_result(at)?;
        self.clear_popped_borrowed_above()?;
        if tracked {
            self.unique_temps.insert(self.temp(base));
        }
        Ok(1 + 2 * extra)
    }

    fn binary(&mut self, op: Opcode, immediate: Option<Opcode>) -> Result<(), LowerError> {
        let top = self.stack.len();
        #[cfg(feature = "f32")]
        if self.has_ts_f32 && top >= 2 && !self.spilled(top - 1) {
            let (l_ent, r_ent) = (self.stack[top - 2], self.stack[top - 1]);
            // `(f32_expr | 0)` / `(f32_expr >> 0)` / `(f32_expr << 0)` -> `ToI32F32`!
            if matches!(op, Opcode::BitOr | Opcode::Sar | Opcode::Shl)
                && r_ent == Entry::Int(0)
                && self.is_f32_entry(l_ent)
            {
                let src = self.operand_f32(top - 2)?;
                self.stack.truncate(top - 2);
                let dst = self.result_register()?;
                let at = self.emit(|b| {
                    b.ab_int(
                        Opcode::F32Unary,
                        dst,
                        src,
                        oxide_core::bytecode::f32_unary::TO_I32,
                    )
                });
                self.push_result(at)?;
                return Ok(());
            }
            use oxide_core::bytecode::f32_binary;
            let f32_op = match op {
                Opcode::Add => Some((f32_binary::ADD, false)),
                Opcode::Sub => Some((f32_binary::SUB, true)),
                Opcode::Mul => Some((f32_binary::MUL, true)),
                Opcode::Div => Some((f32_binary::DIV, true)),
                _ => None,
            };
            if let Some((fop_imm, allow_canon)) = f32_op
                && ((self.is_f32_entry(l_ent) && self.is_safe_f32_partner(r_ent, allow_canon))
                    || (self.is_f32_entry(r_ent) && self.is_safe_f32_partner(l_ent, allow_canon)))
            {
                let left = self.operand_f32(top - 2)?;
                let right = self.operand_f32(top - 1)?;
                self.stack.truncate(top - 2);
                let dst = self.result_register()?;
                let at = self.emit(|b| b.abc_int(Opcode::F32Binary, dst, left, right, fop_imm));
                self.push_result_f32(at)?;
                return Ok(());
            }
        }
        if let (Some(immediate), Entry::Int(value)) = (immediate, self.stack[top - 1]) {
            let left = self.operand(top - 2)?;
            self.stack.truncate(top - 2);
            let dst = self.result_register()?;
            let at = self.emit(|b| b.ab_int(immediate, dst, left, value));
            self.push_result(at)?;
            self.clear_popped_borrowed_above()?;
            return Ok(());
        }
        let (_, [left, right]) = self.pop_operands::<2>()?;
        let dst = self.result_register()?;
        let at = self.emit(|b| b.abc(op, dst, left, right));
        self.push_result(at)?;
        self.clear_popped_borrowed_above()?;
        Ok(())
    }

    #[cfg(feature = "f32")]
    fn range_touches_f32(&self, start_pc: usize, end_pc: usize) -> bool {
        for k in start_pc..end_pc {
            match self.code[k] {
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                    if self.is_f32_reg(self.local_register(l))
                        || self.is_f32_array_reg(self.local_register(l))
                    {
                        return true;
                    }
                }
                Instruction::GetArg(a) => {
                    let r = self.argument_register(a);
                    if self.is_f32_reg(r) || self.is_f32_array_reg(r) {
                        return true;
                    }
                }
                Instruction::GetVar(cv)
                | Instruction::GetVarRef(cv)
                | Instruction::GetVarRefCheck(cv) => {
                    if self.f32_array_closures.contains(&cv) {
                        return true;
                    }
                }
                Instruction::GetField2(m) => {
                    if self
                        .constant_string(m)
                        .is_ok_and(|s| s.flat_latin1() == Some(b"fround"))
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        if self.fusible(end_pc + 1)
            && let Instruction::PutLocal(l)
            | Instruction::InitializeLocal(l)
            | Instruction::SetLocal(l)
            | Instruction::PutLocalCheck(l)
            | Instruction::SetLocalCheck(l) = self.code[end_pc + 1]
            && self.is_f32_reg(self.local_register(l))
        {
            return true;
        }
        false
    }

    /// Lowers `Math.<intrinsic>(...)` directly to `*F32` opcodes inside TypeScript
    /// `: f32` / `: Float32Array` units when `Math` is an unshadowed global and
    /// either the intrinsic is `fround` or the call touches an `f32` operand/target.
    #[cfg(feature = "f32")]
    fn try_lower_math_f32(&mut self, pc: usize, cv: u16) -> Result<Option<usize>, LowerError> {
        let Some(var) = self.function.closure_variables().get(usize::from(cv)) else {
            return Ok(None);
        };
        if !matches!(
            var.source,
            ClosureSource::Global | ClosureSource::ParentGlobal(_)
        ) {
            return Ok(None);
        }
        let ClosureVariableName::Constant(math_const) = var.name else {
            return Ok(None);
        };
        if !self
            .constant_string(math_const)
            .is_ok_and(|s| s.flat_latin1() == Some(b"Math"))
        {
            return Ok(None);
        }
        if !self.fusible(pc + 1)
            || self.perceus.drop_after_use.contains_key(&pc)
            || self.perceus.drop_after_use.contains_key(&(pc + 1))
        {
            return Ok(None);
        }
        let Instruction::GetField2(method_const) = self.code[pc + 1] else {
            return Ok(None);
        };
        let Ok(method_str) = self.constant_string(method_const) else {
            return Ok(None);
        };
        let Some(method_bytes) = method_str.flat_latin1() else {
            return Ok(None);
        };
        // (expected_argc, is_fround, unary_imm, binary_imm)
        use oxide_core::bytecode::{f32_binary, f32_unary};
        let (expected_argc, is_fround, unary_imm, binary_imm): (
            u16,
            bool,
            Option<i32>,
            Option<i32>,
        ) = match method_bytes {
            b"fround" => (1, true, None, None),
            b"sqrt" => (1, false, Some(f32_unary::SQRT), None),
            b"abs" => (1, false, Some(f32_unary::ABS), None),
            b"floor" => (1, false, Some(f32_unary::FLOOR), None),
            b"ceil" => (1, false, Some(f32_unary::CEIL), None),
            b"round" => (1, false, Some(f32_unary::ROUND), None),
            b"trunc" => (1, false, Some(f32_unary::TRUNC), None),
            b"sin" => (1, false, Some(f32_unary::SIN), None),
            b"cos" => (1, false, Some(f32_unary::COS), None),
            b"min" => (2, false, None, Some(f32_binary::MIN)),
            b"max" => (2, false, None, Some(f32_binary::MAX)),
            b"atan2" => (2, false, None, Some(f32_binary::ATAN2)),
            _ => return Ok(None),
        };
        let base_depth = self.stack.len();
        if self.spilled(base_depth + 2 + usize::from(expected_argc)) {
            return Ok(None);
        }
        let arg_base_u32 = (base_depth + 2) as u32;
        let call_depth_u32 = arg_base_u32 + u32::from(expected_argc);

        let mut call_pc = None;
        for k in (pc + 2)..self.code.len() {
            let Some(d) = self.analysis.depth[k] else {
                continue;
            };
            if d < arg_base_u32 {
                return Ok(None);
            }
            if d == call_depth_u32
                && matches!(self.code[k], Instruction::CallMethod(argc) if argc == expected_argc)
            {
                call_pc = Some(k);
                break;
            }
            match self.code[k] {
                Instruction::Return
                | Instruction::ReturnDerived(_)
                | Instruction::Throw
                | Instruction::Yield
                | Instruction::YieldStar
                | Instruction::AsyncYieldStar
                | Instruction::Await
                | Instruction::Gosub(_)
                | Instruction::Ret => return Ok(None),
                Instruction::Goto(t)
                | Instruction::IfFalse(t)
                | Instruction::IfTrue(t)
                | Instruction::Catch(t) => {
                    let t = t as usize;
                    if t < pc + 2 {
                        return Ok(None);
                    }
                }
                _ => {}
            }
        }
        let Some(call_pc) = call_pc else {
            return Ok(None);
        };
        // Verify no jump inside `pc + 2 .. call_pc` jumps past `call_pc`.
        for k in (pc + 2)..call_pc {
            if let Instruction::Goto(t)
            | Instruction::IfFalse(t)
            | Instruction::IfTrue(t)
            | Instruction::Catch(t) = self.code[k]
                && (t as usize) > call_pc
            {
                return Ok(None);
            }
        }
        if !is_fround && !self.range_touches_f32(pc + 2, call_pc) {
            return Ok(None);
        }

        // Push 2 dummy receiver/callee slots so `lower_subrange(pc + 2, call_pc)` matches `analysis.depth`.
        self.stack.push(Entry::Undefined);
        self.stack.push(Entry::Undefined);
        self.lower_subrange(pc + 2, call_pc)?;
        self.pc = call_pc;

        if expected_argc == 1 {
            let arg_reg = self.operand_f32(base_depth + 2)?;
            self.stack.truncate(base_depth);
            let dst = self.result_register()?;
            let at = if is_fround {
                self.emit(|b| b.ab(Opcode::Mov, dst, arg_reg))
            } else if let Some(imm) = unary_imm {
                self.emit(|b| b.ab_int(Opcode::F32Unary, dst, arg_reg, imm))
            } else {
                unreachable!()
            };
            self.push_result_f32(at)?;
        } else {
            let a0 = self.operand_f32(base_depth + 2)?;
            let a1 = self.operand_f32(base_depth + 3)?;
            self.stack.truncate(base_depth);
            let dst = self.result_register()?;
            let imm = binary_imm.expect("binary Math f32 op");
            let at = self.emit(|b| b.abc_int(Opcode::F32Binary, dst, a0, a1, imm));
            self.push_result_f32(at)?;
        }
        self.emit_drop_after_use(call_pc)?;
        Ok(Some(call_pc - pc + 1))
    }

    /// Lowers a call of `fixed` operands and `argc` arguments; returns the
    /// call's register PC.
    fn call(&mut self, op: Opcode, argc: u16, fixed: usize) -> Result<u32, LowerError> {
        let count = fixed + usize::from(argc);
        let base = self
            .stack
            .len()
            .checked_sub(count)
            .ok_or_else(|| LowerError::Internal("symbolic stack underflow".into()))?;
        if self.spilled(base + count - 1) {
            return self.call_from_slots(op, argc, fixed, base);
        }
        let argc = u8::try_from(argc)
            .map_err(|_| LowerError::unsupported("calls with more than 255 arguments"))?;
        // The callee window overlaps the operands in place, so they must sit
        // in their own temporaries; entries below the call are untouched.
        for depth in base..self.stack.len() {
            self.materialize(depth)?;
            let t = self.temp(depth);
            if self.unique_temps.remove(&t) || self.borrowed_temps.remove(&t) {
                let tr = Self::r8(t)?;
                self.emit(|b| b.a(Opcode::EscapeReg, tr));
            }
        }
        self.stack.truncate(base);
        let callee_temp = self.temp(base);
        let callee = Self::r8(callee_temp)?;
        let at = self.emit(|b| b.call(op, callee, callee, argc));
        self.clear_clobbered_borrowed_from(callee_temp);
        self.push_result(at)?;
        Ok(at)
    }

    fn perceus_source_reg(&self, source: PerceusSource) -> Result<u8, LowerError> {
        match source {
            PerceusSource::Param(p) => Self::r8(self.argument_register(p)),
            PerceusSource::Local(l) => Self::r8(self.local_register(l)),
            PerceusSource::PreMaterialized => Err(LowerError::Internal(
                "PreMaterialized has no source reg".into(),
            )),
        }
    }

    fn emit_eager_move_or_borrow(
        &mut self,
        source: PerceusSource,
        is_move: bool,
    ) -> Result<(), LowerError> {
        let depth = self.stack.len();
        self.materialize_all()?;
        let src_reg = self.perceus_source_reg(source)?;
        let dst_reg = Self::r8(self.temp(depth))?;
        self.max_scratch = self.max_scratch.max((depth + 1) as u32);
        let op = if is_move {
            Opcode::MoveUnique
        } else {
            Opcode::BorrowReg
        };
        self.emit(|b| b.ab(op, dst_reg, src_reg));
        self.stack.push(Entry::Canon);
        Ok(())
    }

    fn call_perceus(
        &mut self,
        argc: u16,
        is_method: bool,
        site: &PerceusCallSite,
        tree_return: bool,
    ) -> Result<u32, LowerError> {
        let fixed = if is_method { 2usize } else { 1usize };
        let count = fixed + usize::from(argc);
        let base = self
            .stack
            .len()
            .checked_sub(count)
            .ok_or_else(|| LowerError::Internal("symbolic stack underflow".into()))?;
        if self.spilled(base + count - 1) {
            if let Some(src) = site.linear_arg0 {
                let r = if src == PerceusSource::PreMaterialized {
                    Self::r8(self.temp(base + fixed))?
                } else {
                    self.perceus_source_reg(src)?
                };
                self.emit(|b| b.a(Opcode::EscapeReg, r));
            }
            let op = if is_method {
                Opcode::CallMethod
            } else {
                Opcode::Call
            };
            return self.call_from_slots(op, argc, fixed, base);
        }
        let argc_u8 = u8::try_from(argc)
            .map_err(|_| LowerError::unsupported("calls with more than 255 arguments"))?;
        for d in base..(base + fixed) {
            self.materialize(d)?;
            let t = self.temp(d);
            if self.unique_temps.remove(&t) || self.borrowed_temps.remove(&t) {
                let tr = Self::r8(t)?;
                self.emit(|b| b.a(Opcode::EscapeReg, tr));
            }
        }

        // Materialize all regular (non-linear, non-borrowed) arguments first.
        let mut borrow_mask = 0u8;
        for &(k, _) in &site.borrowed_args {
            borrow_mask |= 1u8 << k;
        }
        for k in 0..usize::from(argc) {
            let is_linear = !is_method && k == 0 && site.linear_arg0.is_some();
            let is_borrowed = k < 8 && (borrow_mask & (1u8 << k)) != 0;
            if is_linear || is_borrowed {
                continue;
            }
            let depth = base + fixed + k;
            self.materialize(depth)?;
            let t = self.temp(depth);
            if self.unique_temps.remove(&t) || self.borrowed_temps.remove(&t) {
                let tr = Self::r8(t)?;
                self.emit(|b| b.a(Opcode::EscapeReg, tr));
            }
        }

        // Emit linear `MoveUnique` BEFORE any `BorrowReg` so zero `BorrowedLocal`
        // exists when moving the unique argument 0. Also clear any popped borrowed
        // scratch temporaries strictly above the call argument window first.
        if site.linear_arg0.is_some() {
            self.clear_popped_borrowed_above()?;
        }
        if let Some(src) = site.linear_arg0 {
            if src == PerceusSource::PreMaterialized {
                self.materialize(base + fixed)?;
            } else {
                let arg0_src = self.perceus_source_reg(src)?;
                let arg0_dst = Self::r8(self.temp(base + fixed))?;
                self.max_scratch = self.max_scratch.max((base + fixed + 1) as u32);
                self.emit(|b| b.ab(Opcode::MoveUnique, arg0_dst, arg0_src));
                self.stack[base + fixed] = Entry::Canon;
            }
        }

        // Emit `BorrowReg` for each read-only borrowed argument.
        for &(k, src) in &site.borrowed_args {
            let depth = base + fixed + usize::from(k);
            if src == PerceusSource::PreMaterialized {
                self.materialize(depth)?;
                let t = self.temp(depth);
                if (site.drop_temp_mask & (1u8 << k)) != 0 {
                    let _ = self.unique_temps.remove(&t);
                } else if self.unique_temps.remove(&t) {
                    let tr = Self::r8(t)?;
                    self.emit(|b| b.a(Opcode::EscapeReg, tr));
                }
                let _ = self.borrowed_temps.remove(&t);
                let _ = self.param_borrowed_temps.remove(&t);
            } else {
                let arg_src = self.perceus_source_reg(src)?;
                let arg_dst = Self::r8(self.temp(depth))?;
                self.max_scratch = self.max_scratch.max((depth + 1) as u32);
                self.emit(|b| b.ab(Opcode::BorrowReg, arg_dst, arg_src));
                self.stack[depth] = Entry::Canon;
            }
        }

        self.stack.truncate(base);
        let base_temp = self.temp(base);
        let callee = Self::r8(base_temp)?;
        let mut imm = u32::from(borrow_mask)
            | (u32::from(site.drop_temp_mask & borrow_mask) << perceus_call::DROP_SHIFT);
        if is_method {
            imm |= perceus_call::METHOD;
        }
        if site.unique_return {
            imm |= perceus_call::UNIQUE_RETURN;
        }
        if site.linear_arg0.is_none() {
            imm |= perceus_call::BORROW_ONLY;
        } else if tree_return {
            imm |= perceus_call::TREE_RETURN;
        }
        let at = self.emit(|b| {
            b.raw(oxide_core::Insn::new(
                Opcode::CallPerceus,
                callee,
                callee,
                argc_u8,
                imm,
            ))
        });
        self.clear_clobbered_borrowed_from(base_temp);
        self.push_result(at)?;
        if site.linear_arg0.is_some() || site.unique_return {
            self.unique_temps.insert(base_temp);
        }
        Ok(at)
    }

    /// Lowers a self-contained stack bytecode subrange `[start_pc .. end_pc)`
    /// (allowing internal ternaries / short-circuit branches), patching all
    /// internal jump fixups locally so fast-path and slow-path duplicates
    /// never collide in `self.labels`.
    fn lower_subrange(&mut self, start_pc: usize, end_pc: usize) -> Result<(), LowerError> {
        let fixup_mark = self.fixups.len();
        let mut saved_labels: Vec<(usize, Option<u32>)> = Vec::new();
        let mut sub_pc = start_pc;
        while sub_pc < end_pc {
            let Some(depth) = self.analysis.depth[sub_pc] else {
                sub_pc += 1;
                continue;
            };
            self.pc = sub_pc;
            self.next_scratch = 0;
            if self.analysis.label[sub_pc] {
                if !saved_labels.iter().any(|&(p, _)| p == sub_pc) {
                    saved_labels.push((sub_pc, self.labels[sub_pc]));
                }
                self.materialize_all()?;
                self.merge_borrowed_temps_at_label(sub_pc, depth);
                self.f32_array_depths = 0;
                self.labels[sub_pc] = Some(self.builder.pc());
                self.last_dest = None;
                self.checked.clear();
                let markers: Vec<usize> = self
                    .analysis
                    .chain(sub_pc)
                    .map(|(_, region)| region)
                    .filter(|region| !region.iterator)
                    .map(|region| region.marker_depth as usize)
                    .collect();
                self.stack.clear();
                for position in 0..depth as usize {
                    self.stack.push(if markers.contains(&position) {
                        Entry::Marker
                    } else {
                        Entry::Canon
                    });
                }
            } else if self.stack.len() != depth as usize {
                return Err(LowerError::Internal(format!(
                    "symbolic stack depth {} at {sub_pc}, expected {depth}",
                    self.stack.len()
                )));
            }
            sub_pc += self.instruction(sub_pc)?;
        }

        // If any branch inside `start_pc..end_pc` jumped to `end_pc`, bind `end_pc` here.
        let targets_end = self.fixups[fixup_mark..]
            .iter()
            .any(|&(_, target)| target == end_pc);
        if targets_end && let Some(depth) = self.analysis.depth.get(end_pc).copied().flatten() {
            if !saved_labels.iter().any(|&(p, _)| p == end_pc) {
                saved_labels.push((end_pc, self.labels[end_pc]));
            }
            self.materialize_all()?;
            self.f32_array_depths = 0;
            self.labels[end_pc] = Some(self.builder.pc());
            self.last_dest = None;
            self.checked.clear();
            let markers: Vec<usize> = self
                .analysis
                .chain(end_pc)
                .map(|(_, region)| region)
                .filter(|region| !region.iterator)
                .map(|region| region.marker_depth as usize)
                .collect();
            self.stack.clear();
            for position in 0..depth as usize {
                self.stack.push(if markers.contains(&position) {
                    Entry::Marker
                } else {
                    Entry::Canon
                });
            }
        }

        let mut i = fixup_mark;
        while i < self.fixups.len() {
            let (at, target) = self.fixups[i];
            if target >= start_pc && target <= end_pc {
                let label = self.labels[target].ok_or_else(|| {
                    LowerError::Internal(format!("scoped jump to {target} has no label"))
                })?;
                self.builder.patch_target(at, label);
                self.fixups.remove(i);
            } else {
                i += 1;
            }
        }
        for (l_pc, prev) in saved_labels {
            self.labels[l_pc] = prev;
        }
        Ok(())
    }

    fn pop_into_park(&mut self, dst_temp: u32, keep_unique: bool) -> Result<(), LowerError> {
        let (val_depth, entry) = self.pop()?;
        if entry == Entry::Canon {
            let src_temp = self.temp(val_depth);
            if self.borrowed_temps.remove(&src_temp) {
                let sr = Self::r8(src_temp)?;
                self.emit(|b| b.a(Opcode::EscapeReg, sr));
            }
            if self.unique_temps.remove(&src_temp) {
                if keep_unique {
                    let (dr, sr) = (Self::r8(dst_temp)?, Self::r8(src_temp)?);
                    self.emit(|b| b.ab(Opcode::MoveUnique, dr, sr));
                    return Ok(());
                }
                let sr = Self::r8(src_temp)?;
                self.emit(|b| b.a(Opcode::EscapeReg, sr));
            }
            self.mov(dst_temp, src_temp)?;
        } else {
            self.copy_popped_boxed(dst_temp, val_depth, entry)?;
        }
        Ok(())
    }

    fn push_spread_keys_pool(&mut self, keys: &[u32]) -> Result<u32, LowerError> {
        let pool_start = self.pool.len() as u32;
        for &key_const in keys {
            let PrimitiveValue::String(s) = self.function.constants()[key_const as usize]
                .as_primitive()
                .ok_or_else(|| LowerError::Internal("spread reuse key not primitive".into()))?
            else {
                return Err(LowerError::Internal("spread reuse key not string".into()));
            };
            let atom_val = self.atom_value(s)?;
            self.pool.push(atom_val);
        }
        Ok(pool_start)
    }

    /// Lowers `cand.with(idx, ...)` (either standalone on `cand_reg` or nested on a
    /// parent slot `(cand_reg, parent_slot_hint, parent_key)`), writing the updated
    /// unique array into `dst_reg`. If `InlineSpread` guard fails, jumps to `slow_jumps`.
    #[allow(clippy::too_many_arguments)]
    fn lower_array_with_core(
        &mut self,
        arr_base: usize,
        get_with_pc: usize,
        idx_end_pc: usize,
        elem_update: &Option<ArrayElemUpdate>,
        call_pc: usize,
        cand_reg: u8,
        parent_slot: Option<(u8, u32, Option<u16>)>,
        park_scratch_base: u32,
        dst_reg: u8,
        flag_reg: u8,
        slow_jumps: &mut Vec<u32>,
    ) -> Result<(), LowerError> {
        let idx_start = get_with_pc + 1;
        let val_start = idx_end_pc + 1;

        match elem_update {
            Some(ArrayElemUpdate::InlineSpread {
                inner_spread_pc,
                inner_field_pcs,
                inner_keys,
                inner_last_pc,
                ..
            }) => {
                let inner_count = inner_keys.len();
                let inner_vals_base = park_scratch_base;
                let scratch_arr = inner_vals_base + inner_count.max(1) as u32;
                let scratch_idx = scratch_arr + 1;
                let scratch_elem = scratch_arr + 2;
                let arr_reg = if parent_slot.is_some() {
                    Self::r8(scratch_arr)?
                } else {
                    cand_reg
                };
                let idx_reg = Self::r8(scratch_idx)?;
                let elem_reg = Self::r8(scratch_elem)?;

                // 1. Evaluate `idx_expr` at stack depth `arr_base + 2` -> `scratch_idx`.
                self.stack.push(Entry::Undefined);
                self.stack.push(Entry::Undefined);
                self.lower_subrange(idx_start, idx_end_pc + 1)?;
                self.pop_into_park(scratch_idx, false)?;
                self.stack.truncate(arr_base);

                // 2. Guard `arr[idx]` with `IsUniqueSpread` before evaluating `ie0..`!
                self.pc = *inner_spread_pc;
                if let Some((slot_hint, pk_const, _)) = parent_slot {
                    let pk = self.name_key(pk_const)?;
                    let sr = Self::r8(scratch_arr)?;
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::GetPackedSlot,
                            sr,
                            cand_reg,
                            slot_hint & 0x7f,
                            pk.raw(),
                        ))
                    });
                    self.emit(|b| b.abc(Opcode::GetElem, elem_reg, sr, idx_reg));
                    self.emit(|b| b.ab(Opcode::IsUniqueSpread, flag_reg, elem_reg));
                    self.emit(|b| b.a(Opcode::LoadUndefined, elem_reg));
                    self.emit(|b| b.a(Opcode::LoadUndefined, sr));
                } else {
                    self.emit(|b| b.abc(Opcode::GetElem, elem_reg, cand_reg, idx_reg));
                    self.emit(|b| b.ab(Opcode::IsUniqueSpread, flag_reg, elem_reg));
                    self.emit(|b| b.a(Opcode::LoadUndefined, elem_reg));
                }
                let jmp = self.emit(|b| b.a_jump(Opcode::JFalse, flag_reg, 0));
                slow_jumps.push(jmp);

                // 3. Evaluate inner override expressions at stack depth `arr_base + 4`.
                for _ in 0..4 {
                    self.stack.push(Entry::Undefined);
                }
                let mut inner_start = *inner_spread_pc + 1;
                for (j, &inner_fpc) in inner_field_pcs.iter().enumerate() {
                    self.lower_subrange(inner_start, inner_fpc)?;
                    self.pc = inner_fpc;
                    self.pop_into_park(inner_vals_base + j as u32, false)?;
                    inner_start = inner_fpc + 1;
                }
                self.stack.truncate(arr_base);

                // 4. Take parent slot (if nested), take unique element, reuse spread, reuse array!
                if let Some((slot_hint, pk_const, alias_local)) = parent_slot {
                    if let Some(al) = alias_local {
                        let r_al = Self::r8(self.local_register(al))?;
                        self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                    }
                    let pk = self.name_key(pk_const)?;
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::TakeUniqueSlot,
                            arr_reg,
                            cand_reg,
                            slot_hint,
                            pk.raw(),
                        ))
                    });
                }
                self.emit(|b| b.abc(Opcode::TakeUniqueElem, elem_reg, arr_reg, idx_reg));
                let inner_pool_start = self.push_spread_keys_pool(inner_keys)?;
                let inner_packed = (inner_pool_start & REUSE_POOL_MASK)
                    | REUSE_TREE_FLAG
                    | ((inner_count as u32) << 24);
                let inner_vals_reg = Self::r8(inner_vals_base)?;
                self.pc = *inner_last_pc;
                self.emit(|b| {
                    b.ab_int(
                        Opcode::ReuseSpreadLit,
                        inner_vals_reg,
                        elem_reg,
                        inner_packed as i32,
                    )
                });
                self.pc = call_pc;
                self.emit(|b| b.abc(Opcode::ReuseArrayWith, inner_vals_reg, arr_reg, idx_reg));
                if dst_reg != inner_vals_reg {
                    self.emit(|b| b.ab(Opcode::MoveUnique, dst_reg, inner_vals_reg));
                }
            }
            Some(ArrayElemUpdate::LinearCall {
                elem_get_cand_pc,
                elem_get_el_pc,
                call_pc: inner_call_pc,
            }) => {
                let Instruction::Call(inner_argc) = self.code[*inner_call_pc] else {
                    return Err(LowerError::Internal("expected inner Call".into()));
                };
                let inner_argc_u8 = u8::try_from(inner_argc)
                    .map_err(|_| LowerError::unsupported("calls with more than 255 arguments"))?;
                let scratch_idx = park_scratch_base;
                let scratch_arr = park_scratch_base + 1;
                let idx_reg = Self::r8(scratch_idx)?;
                let arr_reg = if parent_slot.is_some() {
                    Self::r8(scratch_arr)?
                } else {
                    cand_reg
                };

                // 1. Evaluate `idx_expr` at depth `arr_base + 2`.
                self.stack.push(Entry::Undefined);
                self.stack.push(Entry::Undefined);
                self.lower_subrange(idx_start, idx_end_pc + 1)?;
                self.pop_into_park(scratch_idx, false)?;
                self.stack.truncate(arr_base);

                // 2. Evaluate `callee` + `TakeUniqueElem` + `arg1..` at depth `arr_base + 3`.
                for _ in 0..3 {
                    self.stack.push(Entry::Undefined);
                }
                self.lower_subrange(val_start, *elem_get_cand_pc)?;
                let cal_depth = self.stack.len() - 1;
                self.materialize(cal_depth)?;
                if let Some((slot_hint, pk_const, alias_local)) = parent_slot {
                    if let Some(al) = alias_local {
                        let r_al = Self::r8(self.local_register(al))?;
                        self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                    }
                    let pk = self.name_key(pk_const)?;
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::TakeUniqueSlot,
                            arr_reg,
                            cand_reg,
                            slot_hint,
                            pk.raw(),
                        ))
                    });
                }
                let arg0_depth = self.stack.len();
                let arg0_reg = Self::r8(self.temp(arg0_depth))?;
                self.max_scratch = self.max_scratch.max((arg0_depth + 1) as u32);
                self.pc = *elem_get_el_pc;
                self.emit(|b| b.abc(Opcode::TakeUniqueElem, arg0_reg, arr_reg, idx_reg));
                self.stack.push(Entry::Canon);

                if *elem_get_el_pc + 1 < *inner_call_pc {
                    self.lower_subrange(*elem_get_el_pc + 1, *inner_call_pc)?;
                    for k in 1..usize::from(inner_argc) {
                        let d = cal_depth + 1 + k;
                        self.materialize(d)?;
                        let t = self.temp(d);
                        if self.unique_temps.remove(&t) {
                            let tr = Self::r8(t)?;
                            self.emit(|b| b.a(Opcode::EscapeReg, tr));
                        }
                    }
                }
                self.stack.truncate(arr_base);
                let callee_reg = Self::r8(self.temp(cal_depth))?;
                self.pc = *inner_call_pc;
                self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::CallPerceus,
                        callee_reg,
                        callee_reg,
                        inner_argc_u8,
                        perceus_call::TREE_RETURN,
                    ))
                });
                self.pc = call_pc;
                self.emit(|b| b.abc(Opcode::ReuseArrayWith, callee_reg, arr_reg, idx_reg));
                if dst_reg != callee_reg {
                    self.emit(|b| b.ab(Opcode::MoveUnique, dst_reg, callee_reg));
                }
            }
            None => {
                let scratch_idx = park_scratch_base;
                let scratch_val = park_scratch_base + 1;
                let scratch_arr = park_scratch_base + 2;
                let idx_reg = Self::r8(scratch_idx)?;
                let val_reg = Self::r8(scratch_val)?;
                let arr_reg = if parent_slot.is_some() {
                    Self::r8(scratch_arr)?
                } else {
                    cand_reg
                };

                self.stack.push(Entry::Undefined);
                self.stack.push(Entry::Undefined);
                self.lower_subrange(idx_start, idx_end_pc + 1)?;
                self.pop_into_park(scratch_idx, false)?;
                self.stack.truncate(arr_base);

                for _ in 0..3 {
                    self.stack.push(Entry::Undefined);
                }
                self.lower_subrange(val_start, call_pc)?;
                self.pop_into_park(scratch_val, true)?;
                self.stack.truncate(arr_base);

                if let Some((slot_hint, pk_const, alias_local)) = parent_slot {
                    if let Some(al) = alias_local {
                        let r_al = Self::r8(self.local_register(al))?;
                        self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                    }
                    let pk = self.name_key(pk_const)?;
                    self.emit(|b| {
                        b.raw(oxide_core::Insn::new(
                            Opcode::TakeUniqueSlot,
                            arr_reg,
                            cand_reg,
                            slot_hint,
                            pk.raw(),
                        ))
                    });
                }
                self.pc = call_pc;
                self.emit(|b| b.abc(Opcode::ReuseArrayWith, val_reg, arr_reg, idx_reg));
                if dst_reg != val_reg {
                    self.emit(|b| b.ab(Opcode::MoveUnique, dst_reg, val_reg));
                }
            }
        }
        Ok(())
    }

    /// Lowers standalone `cand.with(idx, ...)` starting at `cand_get_pc` (`GetArg(0)` / `GetLocal(l)`).
    fn lower_reuse_array_with(
        &mut self,
        cand_get_pc: usize,
        aw: ReuseArrayWithPlan,
    ) -> Result<usize, LowerError> {
        let base = self.stack.len();
        self.materialize_all()?;
        let out_reg = Self::r8(self.temp(base))?;
        self.max_scratch = self.max_scratch.max((base + 4) as u32);
        let cand_reg = match aw.candidate {
            ReuseCandidate::Param0 => 1u8,
            ReuseCandidate::Local(l) => Self::r8(self.local_register(l))?,
        };
        let saved_checked = self.checked.clone();
        let park_base = self.reuse_park_base();
        let mut slow_jumps = Vec::new();

        self.lower_array_with_core(
            base,
            aw.get_with_pc,
            aw.idx_end_pc,
            &aw.elem_update,
            aw.call_pc,
            cand_reg,
            None,
            park_base,
            out_reg,
            out_reg,
            &mut slow_jumps,
        )?;

        if !slow_jumps.is_empty() {
            let done_jmp = self.emit(|b| b.jump(Opcode::Jmp, 0));
            let slow_label = self.builder.pc();
            for jmp in slow_jumps {
                self.builder.patch_target(jmp, slow_label);
            }
            self.checked = saved_checked.clone();
            self.pc = cand_get_pc;
            self.emit(|b| b.a(Opcode::EscapeReg, cand_reg));
            self.lower_subrange(cand_get_pc, aw.call_pc + 1)?;
            self.materialize(base)?;
            let _ = self.stack.pop();
            let done_label = self.builder.pc();
            self.builder.patch_target(done_jmp, done_label);
            self.checked = saved_checked;
        }

        self.stack.push(Entry::Canon);
        self.unique_temps.insert(self.temp(base));
        self.last_dest = None;
        Ok(aw.call_pc - cand_get_pc + 1)
    }

    /// Lowers an E4 linear in-place array operation (`PUSH`, `POP`, `INSERT`,
    /// `REMOVE_AT`, `SWAP`, `TRUNCATE`), either standalone on `cand_reg` or
    /// nested on a parent slot `(parent_slot_hint, parent_key, alias_local)`.
    #[allow(clippy::too_many_arguments)]
    fn lower_array_op_core(
        &mut self,
        arr_base: usize,
        kind: &LinearArrayOpKind,
        cand_reg: u8,
        parent_slot: Option<(u8, u32, Option<u16>)>,
        park_scratch_base: u32,
        dst_reg: u8,
    ) -> Result<(), LowerError> {
        use oxide_core::bytecode::array_op;
        let scratch_idx = park_scratch_base;
        let scratch_val = park_scratch_base + 1;
        let scratch_arr = park_scratch_base + 2;
        let idx_reg = Self::r8(scratch_idx)?;
        let val_reg = Self::r8(scratch_val)?;
        let arr_reg = if parent_slot.is_some() {
            Self::r8(scratch_arr)?
        } else {
            cand_reg
        };

        let pad_to_pc = |this: &mut Self, sub_pc: usize| {
            let target = this.analysis.depth[sub_pc].unwrap_or(arr_base as u32) as usize;
            while this.stack.len() < target {
                this.stack.push(Entry::Undefined);
            }
        };

        let (op_c, op_imm, end_pc) = match *kind {
            LinearArrayOpKind::Push {
                val_start_pc,
                val_end_pc,
                end_pc,
            } => {
                pad_to_pc(self, val_start_pc);
                self.lower_subrange(val_start_pc, val_end_pc + 1)?;
                self.pop_into_park(scratch_val, true)?;
                self.stack.truncate(arr_base);
                (0u8, array_op::PUSH, end_pc)
            }
            LinearArrayOpKind::Pop { end_pc } => {
                self.emit(|b| b.a(Opcode::LoadUndefined, val_reg));
                (0u8, array_op::POP, end_pc)
            }
            LinearArrayOpKind::Insert {
                idx_start_pc,
                idx_end_pc,
                val_start_pc,
                end_pc,
            } => {
                pad_to_pc(self, idx_start_pc);
                self.lower_subrange(idx_start_pc, idx_end_pc + 1)?;
                self.pop_into_park(scratch_idx, false)?;
                self.stack.truncate(arr_base);

                pad_to_pc(self, val_start_pc);
                self.lower_subrange(val_start_pc, end_pc)?;
                self.pop_into_park(scratch_val, true)?;
                self.stack.truncate(arr_base);
                (idx_reg, array_op::INSERT, end_pc)
            }
            LinearArrayOpKind::RemoveAt {
                idx_start_pc,
                idx_end_pc,
                end_pc,
            } => {
                pad_to_pc(self, idx_start_pc);
                self.lower_subrange(idx_start_pc, idx_end_pc + 1)?;
                self.pop_into_park(scratch_idx, false)?;
                self.stack.truncate(arr_base);
                self.emit(|b| b.a(Opcode::LoadUndefined, val_reg));
                (idx_reg, array_op::REMOVE_AT, end_pc)
            }
            LinearArrayOpKind::Swap {
                idx_i_pc,
                idx_j_pc,
                end_pc,
            } => {
                pad_to_pc(self, idx_i_pc);
                self.lower_subrange(idx_i_pc, idx_i_pc + 1)?;
                self.pop_into_park(scratch_idx, false)?;
                self.stack.truncate(arr_base);

                pad_to_pc(self, idx_j_pc);
                self.lower_subrange(idx_j_pc, idx_j_pc + 1)?;
                self.pop_into_park(scratch_val, false)?;
                self.stack.truncate(arr_base);
                (idx_reg, array_op::SWAP, end_pc)
            }
            LinearArrayOpKind::Truncate {
                len_start_pc,
                end_pc,
            } => {
                pad_to_pc(self, len_start_pc);
                self.lower_subrange(len_start_pc, end_pc)?;
                self.pop_into_park(scratch_idx, false)?;
                self.stack.truncate(arr_base);
                self.emit(|b| b.a(Opcode::LoadUndefined, val_reg));
                (idx_reg, array_op::TRUNCATE, end_pc)
            }
        };

        if let Some((slot_hint, pk_const, alias_local)) = parent_slot {
            if let Some(al) = alias_local {
                let r_al = Self::r8(self.local_register(al))?;
                self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
            }
            let pk = self.name_key(pk_const)?;
            self.emit(|b| {
                b.raw(oxide_core::Insn::new(
                    Opcode::TakeUniqueSlot,
                    arr_reg,
                    cand_reg,
                    slot_hint,
                    pk.raw(),
                ))
            });
        }
        self.pc = end_pc;
        self.emit(|b| {
            b.raw(oxide_core::Insn::new(
                Opcode::ReuseArrayOp,
                val_reg,
                arr_reg,
                op_c,
                op_imm,
            ))
        });
        if dst_reg != val_reg {
            self.emit(|b| b.ab(Opcode::MoveUnique, dst_reg, val_reg));
        }
        Ok(())
    }

    /// Lowers a standalone [`ReuseArrayOpPlan`] starting at `start_pc`.
    fn lower_reuse_array_op(
        &mut self,
        start_pc: usize,
        aop: ReuseArrayOpPlan,
    ) -> Result<usize, LowerError> {
        let base = self.stack.len();
        self.materialize_all()?;
        let out_reg = Self::r8(self.temp(base))?;
        self.max_scratch = self.max_scratch.max((base + 5) as u32);
        let cand_reg = match aop.candidate {
            ReuseCandidate::Param0 => 1u8,
            ReuseCandidate::Local(l) => Self::r8(self.local_register(l))?,
        };
        let park_base = self.reuse_park_base();
        self.lower_array_op_core(base, &aop.kind, cand_reg, None, park_base, out_reg)?;
        self.stack.push(Entry::Canon);
        self.unique_temps.insert(self.temp(base));
        self.last_dest = None;
        Ok(aop.end_pc() - start_pc + 1)
    }

    /// Lowers `{ ...cand, k0: e0, ..., k_{K-1}: e_{K-1} }` at `obj_pc` (`Instruction::Object`)
    /// with runtime `IsUniqueSpread` / `IsUniqueFieldSpread` guards, supporting internal
    /// ternaries, local field aliases, and multiple nested child updates.
    fn lower_reuse_spread(
        &mut self,
        obj_pc: usize,
        sp: ReuseSpreadPlan,
    ) -> Result<usize, LowerError> {
        let base = self.stack.len();
        self.materialize_all()?;
        let out_reg = Self::r8(self.temp(base))?;
        self.max_scratch = self.max_scratch.max((base + 1) as u32);
        let cand_reg = match sp.candidate {
            ReuseCandidate::Param0 => 1u8,
            ReuseCandidate::Local(l) => Self::r8(self.local_register(l))?,
        };
        let alias_locals = self
            .perceus
            .spread_clear_aliases
            .remove(&obj_pc)
            .unwrap_or_default();

        self.pc = sp.spread_pc;
        let mut slow_jumps = Vec::new();
        let mut emitted_field_guard = false;
        for nest in &sp.nested {
            if let NestedFieldUpdate::InlineSpread {
                parent_key,
                parent_slot_hint,
                ..
            } = *nest
            {
                let pk = self.name_key(parent_key)?;
                self.emit(|b| {
                    b.raw(oxide_core::Insn::new(
                        Opcode::IsUniqueFieldSpread,
                        out_reg,
                        cand_reg,
                        parent_slot_hint,
                        pk.raw(),
                    ))
                });
                slow_jumps.push(self.emit(|b| b.a_jump(Opcode::JFalse, out_reg, 0)));
                emitted_field_guard = true;
            }
        }
        if !emitted_field_guard {
            self.emit(|b| b.ab(Opcode::IsUniqueSpread, out_reg, cand_reg));
            slow_jumps.push(self.emit(|b| b.a_jump(Opcode::JFalse, out_reg, 0)));
        }
        let saved_checked = self.checked.clone();

        // ---- Fast path: evaluate overrides left-to-right, then ReuseSpreadLit ----
        let count = sp.keys.len();
        let has_nested = !sp.nested.is_empty();
        let keep_unique_fields = sp.tree_mode
            && !sp.nested.iter().any(|n| {
                matches!(
                    n,
                    NestedFieldUpdate::ArrayWith {
                        elem_update: Some(ArrayElemUpdate::InlineSpread { .. }),
                        ..
                    }
                )
            });
        self.stack.push(Entry::Undefined);
        let park_base = self.reuse_park_base();
        let inner_park = park_base + count as u32;
        let mut expr_start = sp.spread_pc + 1;

        for (i, &field_pc) in sp.field_pcs.iter().enumerate() {
            if let Some(nest) = sp.nested.iter().find(|n| n.override_idx() == i) {
                let outer_slot_reg = Self::r8(park_base + i as u32)?;
                match nest {
                    NestedFieldUpdate::InlineSpread {
                        parent_key,
                        parent_slot_hint,
                        inner_obj_pc,
                        inner_spread_pc,
                        inner_field_pcs,
                        inner_keys,
                        inner_last_pc,
                        ..
                    } => {
                        let inner_count = inner_keys.len();
                        self.stack.push(Entry::Undefined);
                        let mut inner_start = *inner_spread_pc + 1;
                        for (j, &inner_fpc) in inner_field_pcs.iter().enumerate() {
                            self.lower_subrange(inner_start, inner_fpc)?;
                            self.pc = inner_fpc;
                            self.pop_into_park(inner_park + j as u32, false)?;
                            inner_start = inner_fpc + 1;
                        }
                        let _ = self.stack.pop();
                        for &al in &alias_locals {
                            let r_al = Self::r8(self.local_register(al))?;
                            self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                        }
                        let child_temp = inner_park + inner_count.max(1) as u32;
                        let child_reg = Self::r8(child_temp)?;
                        let inner_park_reg = Self::r8(inner_park)?;
                        let pk = self.name_key(*parent_key)?;
                        self.pc = *inner_obj_pc;
                        self.emit(|b| {
                            b.raw(oxide_core::Insn::new(
                                Opcode::TakeUniqueSlot,
                                child_reg,
                                cand_reg,
                                *parent_slot_hint,
                                pk.raw(),
                            ))
                        });
                        let inner_pool_start = self.push_spread_keys_pool(inner_keys)?;
                        let inner_packed = (inner_pool_start & REUSE_POOL_MASK)
                            | REUSE_TREE_FLAG
                            | ((inner_count as u32) << 24);
                        self.pc = *inner_last_pc;
                        self.emit(|b| {
                            b.ab_int(
                                Opcode::ReuseSpreadLit,
                                inner_park_reg,
                                child_reg,
                                inner_packed as i32,
                            )
                        });
                        self.emit(|b| b.ab(Opcode::MoveUnique, outer_slot_reg, inner_park_reg));
                    }
                    NestedFieldUpdate::LinearCall {
                        parent_key,
                        parent_slot_hint,
                        alias_local,
                        get_cand_pc,
                        get_field_pc,
                        call_pc,
                        argc,
                        ..
                    } => {
                        let argc_u8 = u8::try_from(*argc).map_err(|_| {
                            LowerError::unsupported("calls with more than 255 arguments")
                        })?;
                        self.lower_subrange(expr_start, *get_cand_pc)?;
                        let cal_depth = self.stack.len() - 1;
                        self.materialize(cal_depth)?;
                        let arg0_depth = self.stack.len();
                        self.stack.push(Entry::Undefined);
                        let after_proj = match *get_field_pc {
                            Some(gf) => gf + 1,
                            None => *get_cand_pc + 1,
                        };
                        if after_proj < *call_pc {
                            self.lower_subrange(after_proj, *call_pc)?;
                            for k in 1..usize::from(*argc) {
                                let d = cal_depth + 1 + k;
                                self.materialize(d)?;
                                let t = self.temp(d);
                                if self.unique_temps.remove(&t) {
                                    let tr = Self::r8(t)?;
                                    self.emit(|b| b.a(Opcode::EscapeReg, tr));
                                }
                            }
                        }
                        if let Some(al) = *alias_local {
                            let r_al = Self::r8(self.local_register(al))?;
                            self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                        }
                        for &al in &alias_locals {
                            let r_al = Self::r8(self.local_register(al))?;
                            self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                        }
                        let arg0_reg = Self::r8(self.temp(arg0_depth))?;
                        self.max_scratch = self.max_scratch.max((arg0_depth + 1) as u32);
                        let pk = self.name_key(*parent_key)?;
                        self.pc = *get_cand_pc;
                        self.emit(|b| {
                            b.raw(oxide_core::Insn::new(
                                Opcode::TakeUniqueSlot,
                                arg0_reg,
                                cand_reg,
                                *parent_slot_hint,
                                pk.raw(),
                            ))
                        });
                        self.stack.truncate(cal_depth);
                        let callee_reg = Self::r8(self.temp(cal_depth))?;
                        self.pc = *call_pc;
                        self.emit(|b| {
                            b.raw(oxide_core::Insn::new(
                                Opcode::CallPerceus,
                                callee_reg,
                                callee_reg,
                                argc_u8,
                                perceus_call::TREE_RETURN,
                            ))
                        });
                        self.emit(|b| b.ab(Opcode::MoveUnique, outer_slot_reg, callee_reg));
                    }
                    NestedFieldUpdate::ArrayWith {
                        parent_key,
                        parent_slot_hint,
                        alias_local,
                        get_cand_pc,
                        get_field_pc,
                        idx_end_pc,
                        elem_update,
                        call_pc,
                        ..
                    } => {
                        let get_with_pc = match *get_field_pc {
                            Some(gf) => gf + 1,
                            None => *get_cand_pc + 1,
                        };
                        let flag_reg = Self::r8(inner_park + 3)?;
                        self.lower_array_with_core(
                            base + 1,
                            get_with_pc,
                            *idx_end_pc,
                            elem_update,
                            *call_pc,
                            cand_reg,
                            Some((*parent_slot_hint, *parent_key, *alias_local)),
                            inner_park,
                            outer_slot_reg,
                            flag_reg,
                            &mut slow_jumps,
                        )?;
                        for &al in &alias_locals {
                            let r_al = Self::r8(self.local_register(al))?;
                            self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                        }
                    }
                    NestedFieldUpdate::ArrayOp {
                        parent_key,
                        parent_slot_hint,
                        alias_local,
                        kind,
                        ..
                    } => {
                        self.max_scratch = self.max_scratch.max((base + 6) as u32);
                        self.lower_array_op_core(
                            base + 1,
                            kind,
                            cand_reg,
                            Some((*parent_slot_hint, *parent_key, *alias_local)),
                            inner_park,
                            outer_slot_reg,
                        )?;
                        for &al in &alias_locals {
                            let r_al = Self::r8(self.local_register(al))?;
                            self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
                        }
                    }
                }
                expr_start = field_pc + 1;
                continue;
            }

            self.lower_subrange(expr_start, field_pc)?;
            self.pc = field_pc;
            let dst_temp = if !has_nested && count == 1 {
                self.temp(base)
            } else {
                park_base + i as u32
            };
            self.pop_into_park(dst_temp, keep_unique_fields)?;
            expr_start = field_pc + 1;
        }

        for &al in &alias_locals {
            let r_al = Self::r8(self.local_register(al))?;
            self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
        }

        let vals_base_reg = if !has_nested && count <= 1 {
            out_reg
        } else {
            Self::r8(park_base)?
        };
        let pool_start = self.push_spread_keys_pool(&sp.keys)?;
        let tree_bit = if sp.tree_mode { REUSE_TREE_FLAG } else { 0 };
        let packed = (pool_start & REUSE_POOL_MASK) | tree_bit | ((count as u32) << 24);
        self.pc = sp.last_pc;
        self.emit(|b| {
            b.ab_int(
                Opcode::ReuseSpreadLit,
                vals_base_reg,
                cand_reg,
                packed as i32,
            )
        });
        if has_nested || count >= 2 {
            self.emit(|b| b.ab(Opcode::MoveUnique, out_reg, vals_base_reg));
        }
        self.stack.pop();
        let done_jmp = self.emit(|b| b.jump(Opcode::Jmp, 0));

        // ---- Slow path: full ECMA-262 CopyData before evaluating overrides ----
        let slow_label = self.builder.pc();
        for jmp in slow_jumps {
            self.builder.patch_target(jmp, slow_label);
        }
        self.checked = saved_checked.clone();
        self.pc = obj_pc;
        for &al in &alias_locals {
            let r_al = Self::r8(self.local_register(al))?;
            self.emit(|b| b.a(Opcode::EscapeReg, r_al));
        }
        self.emit(|b| b.a(Opcode::EscapeReg, cand_reg));
        let slots = self.literal_slots(obj_pc);
        self.emit(|b| b.a_count(Opcode::NewObject, out_reg, slots));
        self.stack.push(Entry::Canon);
        self.pc = sp.spread_pc;
        self.emit(|b| b.ab(Opcode::CopyData, out_reg, cand_reg));
        if sp.spread_pc < sp.last_pc {
            self.lower_subrange(sp.spread_pc + 1, sp.last_pc + 1)?;
        }
        self.stack.pop();
        for &al in &alias_locals {
            let r_al = Self::r8(self.local_register(al))?;
            self.emit(|b| b.a(Opcode::LoadUndefined, r_al));
        }

        // ---- Join ----
        let done_label = self.builder.pc();
        self.builder.patch_target(done_jmp, done_label);
        self.checked = saved_checked;
        self.stack.push(Entry::Canon);
        self.unique_temps.insert(self.temp(base));
        self.last_dest = None;
        Ok(sp.last_pc - obj_pc + 1)
    }

    fn clear_dead_slots_before_suspend(&mut self, pc: usize) -> Result<(), LowerError> {
        let dead_slots: Vec<u16> = self
            .liveness
            .dead_physical_slots_at(pc, &self.layout.coalesced)
            .collect();
        for slot in dead_slots {
            let register = self.layout.physical_local(slot);
            self.on_local(register, false, true, |b, a| b.a(Opcode::LoadUndefined, a))?;
        }
        Ok(())
    }

    /// A call whose window reaches the spill scope: on a run of scratch registers when it
    /// fits, else as a spread call over an array of the arguments
    /// (`CallSpread` copies a dense array without the iterator protocol).
    fn call_from_slots(
        &mut self,
        op: Opcode,
        argc: u16,
        fixed: usize,
        base: usize,
    ) -> Result<u32, LowerError> {
        let count = fixed + usize::from(argc);
        let dst = if count < SCRATCH as usize {
            let run = self.scratch_run(count)?;
            for (index, depth) in (base..self.stack.len()).enumerate() {
                self.copy_entry(u32::from(run) + index as u32, depth)?;
            }
            run
        } else {
            let (spread, receiver) = match op {
                Opcode::Call => (Opcode::CallSpread, None),
                Opcode::CallMethod => (Opcode::CallSpread, Some(base)),
                Opcode::New => (Opcode::NewSpread, Some(base + 1)),
                _ => {
                    return Err(LowerError::Internal(format!(
                        "a {} past the window",
                        op.name()
                    )));
                }
            };
            let callee = if op == Opcode::CallMethod {
                base + 1
            } else {
                base
            };
            // Callee, receiver or new.target, then the array.
            let run = self.scratch_run(3)?;
            self.array_of(u32::from(run) + 2, base + fixed)?;
            self.copy_entry(u32::from(run), callee)?;
            match receiver {
                Some(depth) => self.copy_entry(u32::from(run) + 1, depth)?,
                None => self.load(u32::from(run) + 1, Entry::Undefined)?,
            }
            self.stack.truncate(base);
            let at = self.emit(|b| b.call(spread, run, run, 0));
            self.written(base, run)?;
            self.stack.push(Entry::Canon);
            return Ok(at);
        };
        self.stack.truncate(base);
        let argc = argc as u8;
        let at = self.emit(|b| b.call(op, dst, dst, argc));
        self.written(base, dst)?;
        self.stack.push(Entry::Canon);
        Ok(at)
    }

    /// An array literal whose elements reach the spill scope.
    fn array_from_slots(&mut self, base: usize) -> Result<(), LowerError> {
        let count = self.stack.len() - base;
        let dst = if count < SCRATCH as usize {
            let run = self.scratch_run(count)?;
            for (index, depth) in (base..self.stack.len()).enumerate() {
                self.copy_entry(u32::from(run) + index as u32, depth)?;
            }
            self.emit(|b| b.ab_range(Opcode::NewArray, run, run, count as u32));
            run
        } else {
            let run = self.scratch_run(1)?;
            self.array_of(u32::from(run), base)?;
            run
        };
        self.stack.truncate(base);
        self.written(base, dst)?;
        self.stack.push(Entry::Canon);
        Ok(())
    }

    /// Builds in `dst` an array of the entries from `first` to the top, one
    /// element at a time: an empty `NewArray`, then a `DefineElem` per
    /// entry through the two scratch registers after `dst`'s run.
    fn array_of(&mut self, dst: u32, first: usize) -> Result<(), LowerError> {
        let array = Self::r8(dst)?;
        self.emit(|b| b.ab_range(Opcode::NewArray, array, array, 0));
        let (index, value) = (self.rotating()?, self.rotating()?);
        if index == array || value == array {
            return Err(LowerError::Internal(
                "an array's scratch registers overlap".into(),
            ));
        }
        for (position, depth) in (first..self.stack.len()).enumerate() {
            let position = i32::try_from(position)
                .map_err(|_| LowerError::unsupported("arrays of more than 2^31 elements"))?;
            self.emit(|b| b.a_int(Opcode::LoadInt, index, position));
            self.copy_entry(u32::from(value), depth)?;
            self.emit(|b| b.abc(Opcode::DefineElem, array, index, value));
        }
        Ok(())
    }

    /// The constant-pool slots of a regular-expression literal: its source,
    /// then its flags, as atoms.
    fn regexp_constants(&mut self, index: u32) -> Result<u32, LowerError> {
        let (pattern, program) = self
            .function
            .constants()
            .get(index as usize)
            .and_then(|constant| constant.as_regexp())
            .ok_or_else(|| LowerError::Internal(format!("constant {index} is not a RegExp")))?;
        let source = self.atom_value(pattern)?;
        let flags = CoreValue::string(
            self.runtime
                .heap_mut()
                .intern(&program.flags().canonical_string())?,
        );
        let slot = self.pool.len() as u32;
        self.pool.push(source);
        self.pool.push(flags);
        Ok(slot)
    }

    /// `ForInNext` and the `IfFalse` that consumes its done flag: one
    /// register instruction that stores the key and jumps to the loop body,
    /// or falls through when the enumeration is exhausted.
    fn for_in_next(&mut self, pc: usize) -> Result<usize, LowerError> {
        let target = match self.code.get(pc + 1) {
            Some(Instruction::IfFalse(target)) if self.fusible(pc + 1) => *target as usize,
            _ => return Err(LowerError::Internal("ForInNext without its IfFalse".into())),
        };
        let iterator = self.operand(self.stack.len() - 1)?;
        self.materialize_all()?;
        let key = self.result_register()?;
        self.emit_storing_jump(
            |b| b.ab_jump(Opcode::ForInNext, key, iterator, 0),
            key,
            target,
        );
        self.stack.push(Entry::Canon);
        Ok(2)
    }

    // ---- iterator records, `new.target`, private names, templates ----

    /// Pushes `count` canonical entries (values an instruction wrote to the
    /// temporaries at their depths).
    fn push_canon(&mut self, count: usize) {
        let start = self.stack.len();
        for i in 0..count {
            let d = start + i;
            if d < 64 {
                self.f32_array_depths &= !(1u64 << d);
            }
            if !self.spilled(d) {
                let t = self.temp(d);
                self.borrowed_temps.remove(&t);
                self.param_borrowed_temps.remove(&t);
            }
            self.stack.push(Entry::Canon);
        }
        self.max_scratch = self.max_scratch.max(self.stack.len() as u32);
        self.last_dest = None;
    }

    /// The depth of the iterator record that occupies the top `count`
    /// entries.
    fn record_base(&self, count: usize) -> Result<usize, LowerError> {
        self.stack
            .len()
            .checked_sub(count)
            .ok_or_else(|| LowerError::Internal("iterator record underflow".into()))
    }

    /// The depth of the innermost iterator record active at stack PC `pc`.
    fn innermost_iterator(&self, pc: usize) -> Result<usize, LowerError> {
        let (_, region) = self
            .analysis
            .chain(pc)
            .next()
            .ok_or_else(|| LowerError::Internal("no iterator record".into()))?;
        if !region.iterator {
            return Err(LowerError::Internal("innermost region is a catch".into()));
        }
        Ok(region.marker_depth as usize)
    }

    fn new_target_register(&self) -> Result<u8, LowerError> {
        let register = self
            .layout
            .new_target
            .ok_or_else(|| LowerError::Internal("new.target without its register".into()))?;
        Self::r8(register)
    }

    /// What a private name binding holds: a field's name, a method, an
    /// accessor half.
    fn private_kind(&self, source: PrivateNameSource) -> Result<ClosureVariableKind, LowerError> {
        let kind = match source {
            PrivateNameSource::Local(local) => self
                .function
                .local_definitions()
                .get(usize::from(local))
                .map(|definition| definition.kind),
            PrivateNameSource::Closure(closure) => self
                .function
                .closure_variables()
                .get(usize::from(closure))
                .map(|variable| variable.kind),
        };
        kind.ok_or_else(|| LowerError::Internal("private name out of range".into()))
    }

    /// Pushes the value of a private name binding.
    fn load_private(&mut self, source: PrivateNameSource) -> Result<(), LowerError> {
        match source {
            PrivateNameSource::Local(local) => self.get_local(local, false),
            PrivateNameSource::Closure(closure) => self.load_captured(closure),
        }
    }

    /// The frozen template object of a tagged template site: the cooked
    /// strings (`undefined` for an invalid escape) with a frozen `raw` array
    /// of the raw strings, built once per site and kept in the constant pool.
    fn template_entry(
        &mut self,
        cooked: &[Option<JsString>],
        raw: &[JsString],
    ) -> Result<CoreValue, LowerError> {
        let mut cooked_values = Vec::with_capacity(cooked.len());
        for string in cooked {
            cooked_values.push(match string {
                Some(string) => self.atom_value(string)?,
                None => CoreValue::UNDEFINED,
            });
        }
        let mut raw_values = Vec::with_capacity(raw.len());
        for string in raw {
            raw_values.push(self.atom_value(string)?);
        }
        let object = self
            .runtime
            .template_object(&cooked_values, &raw_values)
            .map_err(LowerError::Heap)?;
        let value = CoreValue::object(object);
        self.runtime.heap_mut().roots().push(value);
        Ok(value)
    }

    // ---- bindings ----

    fn load_cell(&mut self, cell: u32) -> Result<(), LowerError> {
        let cell = self.cell_operand(cell)?;
        let dst = self.result_register()?;
        let at = self.emit(|b| b.ab(Opcode::LoadCell, dst, cell));
        self.push_result(at)?;
        Ok(())
    }

    /// A cell register as an operand: itself, or a scratch temporary holding
    /// it when it is past the window.
    fn cell_operand(&mut self, cell: u32) -> Result<u8, LowerError> {
        if !Self::is_wide(cell) {
            return Self::r8(cell);
        }
        let scratch = self.scratch()?;
        let (spill, slot) = self.spill_slot(cell)?;
        self.emit(|b| b.ab_int(Opcode::LoadSlot, scratch, spill, slot));
        Ok(scratch)
    }

    fn get_local(&mut self, local: u16, check: bool) -> Result<(), LowerError> {
        let register = self.local_register(local);
        if self.captured_locals[local as usize] {
            if check {
                let name = self.local_key(local)?;
                self.check_cell_init(register, name)?;
            }
            self.load_cell(register)
        } else {
            if check {
                let name = self.local_key(local)?;
                self.check_init(register, name)?;
            }
            if Self::is_wide(register) {
                let dst = self.result_register()?;
                let (spill, slot) = self.spill_slot(register)?;
                let at = self.emit(|b| b.ab_int(Opcode::LoadSlot, dst, spill, slot));
                self.push_result(at)?;
            } else {
                self.stack.push(if self.is_f32_reg(register) {
                    Entry::F32Reg(register)
                } else {
                    Entry::Reg(register)
                });
            }
            Ok(())
        }
    }

    fn put_local(&mut self, local: u16, keep: bool, check: bool) -> Result<(), LowerError> {
        let register = self.local_register(local);
        let captured = self.captured_locals[local as usize];
        if check {
            let name = self.local_key(local)?;
            // An emitted check ends the producer's eligibility for
            // retargeting, which would otherwise move the write before it.
            if captured {
                self.check_cell_init(register, name)?;
            } else {
                self.check_init(register, name)?;
            }
        }
        if self.perceus.drop_before_put.contains(&self.pc)
            && !captured
            && !Self::is_wide(register)
            && !self.stack.contains(&Entry::Reg(register))
        {
            let reg = Self::r8(register)?;
            self.emit(|b| b.a(Opcode::DropReg, reg));
        }
        self.store(register, captured, keep)?;
        if !captured {
            // A plain register holding a value read before this point stays
            // initialized; stores of EMPTY go through SetLocalUninitialized.
            self.checked.insert(register);
        }
        Ok(())
    }

    /// Pops the top value into `register` (or its cell); pushes it back for
    /// the `Set*` forms.
    fn store(&mut self, register: u32, captured: bool, keep: bool) -> Result<(), LowerError> {
        if captured {
            let value = self.operand(self.stack.len() - 1)?;
            let (_, entry) = self.pop()?;
            // The scratch slot is the popped entry's: load the cell above it.
            self.stack.push(entry);
            let cell = self.cell_operand(register)?;
            self.stack.pop();
            self.emit(|b| b.ab(Opcode::StoreCell, cell, value));
            if keep {
                self.stack.push(entry);
            }
        } else if Self::is_wide(register) {
            let depth = self.stack.len() - 1;
            let value = self.canonical(depth)?;
            let (spill, slot) = self.spill_slot(register)?;
            self.emit(|b| b.ab_int(Opcode::StoreSlot, value, spill, slot));
            if !keep {
                self.pop()?;
            }
        } else {
            let (depth, entry) = self.pop()?;
            self.store_register(register, depth, entry)?;
            if keep {
                self.stack.push(if self.is_f32_reg(register) {
                    Entry::F32Reg(register)
                } else {
                    Entry::Reg(register)
                });
            }
        }
        Ok(())
    }

    fn load_captured(&mut self, closure: u16) -> Result<(), LowerError> {
        let dst = self.result_register()?;
        let at = self.emit(|b| b.a_capture(Opcode::LoadCaptured, dst, u32::from(closure)));
        self.push_result(at)?;
        Ok(())
    }

    fn store_captured(&mut self, closure: u16, keep: bool) -> Result<(), LowerError> {
        let value = self.operand(self.stack.len() - 1)?;
        let (_, entry) = self.pop()?;
        self.emit(|b| b.a_capture(Opcode::StoreCaptured, value, u32::from(closure)));
        if keep {
            self.stack.push(entry);
        }
        Ok(())
    }

    fn global_read(&mut self, op: Opcode, closure: u16) -> Result<(), LowerError> {
        let key = self.closure_key(closure)?;
        let dst = self.result_register()?;
        let at = self.emit(|b| b.a_key(op, dst, key));
        self.push_result(at)?;
        Ok(())
    }

    fn global_write(&mut self, op: Opcode, closure: u16) -> Result<(), LowerError> {
        let key = self.closure_key(closure)?;
        let (_, [value]) = self.pop_operands::<1>()?;
        if op == Opcode::DefineGlobal {
            let flags = self.global_flags();
            self.emit(|b| b.raw(oxide_core::Insn::new(op, value, flags, 0, key.raw())));
        } else {
            self.emit(|b| b.a_key(op, value, key));
        }
        Ok(())
    }

    /// The `global` flags of this code's declarations: `eval` code's
    /// bindings are configurable.
    fn global_flags(&self) -> u8 {
        if self.function.metadata().eval_kind == EvalKind::None {
            0
        } else {
            oxide_core::bytecode::opcode::global::EVAL
        }
    }

    // ---- shuffles ----

    /// Replaces the top `inputs` entries with `mapping.len()` entries, the
    /// `j`-th being the old entry `mapping[j]` (indices from the lowest of
    /// the inputs). Non-canonical entries move for free; canonical ones move
    /// between temporaries as one parallel move.
    fn permute(&mut self, inputs: usize, mapping: &[usize]) -> Result<(), LowerError> {
        let base = self
            .stack
            .len()
            .checked_sub(inputs)
            .ok_or_else(|| LowerError::Internal("symbolic stack underflow".into()))?;
        let old: Vec<Entry> = self.stack.split_off(base);
        if old.contains(&Entry::Marker) {
            return Err(LowerError::Internal("shuffle across a catch marker".into()));
        }
        self.f32_array_depths = 0;
        let mut moves = Vec::new();
        for (position, &source) in mapping.iter().enumerate() {
            let entry = old[source];
            if matches!(entry, Entry::Canon | Entry::CanonF32) && source != position {
                moves.push((self.temp(base + position), self.temp(base + source)));
            }
            self.stack.push(entry);
        }
        self.parallel_move(moves)
    }

    /// Performs `dst <- src` moves as if simultaneously; destinations are
    /// distinct. Cycles are broken with `Swap`.
    fn parallel_move(&mut self, mut moves: Vec<(u32, u32)>) -> Result<(), LowerError> {
        moves.retain(|&(dst, src)| dst != src);
        while !moves.is_empty() {
            let free = moves
                .iter()
                .position(|&(dst, _)| moves.iter().all(|&(_, src)| src != dst));
            if let Some(index) = free {
                let (dst, src) = moves.remove(index);
                self.mov(dst, src)?;
                continue;
            }
            // Every destination is still to be read: a cycle.
            let (dst, src) = moves.remove(0);
            self.swap(dst, src)?;
            for pending in &mut moves {
                if pending.1 == dst {
                    pending.1 = src;
                } else if pending.1 == src {
                    pending.1 = dst;
                }
            }
            moves.retain(|&(dst, src)| dst != src);
        }
        Ok(())
    }

    // ---- allocation forms ----

    fn constant_value(&self, entry: Entry) -> Option<CoreValue> {
        Some(match entry {
            Entry::Int(value) => CoreValue::int32(value),
            Entry::F32Const(bits) => {
                let d = f64::from(f32::from_bits(bits as u32));
                if !(d == 0.0 && d.is_sign_negative())
                    && d.fract() == 0.0
                    && d >= f64::from(i32::MIN)
                    && d <= f64::from(i32::MAX)
                {
                    CoreValue::int32(d as i32)
                } else {
                    CoreValue::number(d)
                }
            }
            Entry::Undefined => CoreValue::UNDEFINED,
            Entry::Null => CoreValue::NULL,
            Entry::Bool(value) => CoreValue::bool(value),
            Entry::Const(index) if self.pool[index as usize].as_object().is_none() => {
                self.pool[index as usize]
            }
            _ => return None,
        })
    }

    /// Only a straight-line run of static, unique data definitions may
    /// initialize slots directly. Nested value evaluation may call JS, but
    /// nothing can observe the literal before its definitions complete.
    fn plain_literal(
        &mut self,
        pc: usize,
        allow_single: bool,
    ) -> Result<Option<(u8, usize)>, LowerError> {
        let Some(base) = self.analysis.depth[pc] else {
            return Ok(None);
        };
        if self.spilled(base as usize) {
            return Ok(None);
        }
        let mut fields = Vec::new();
        for next in pc + 1..self.code.len() {
            let Some(depth) = self.analysis.depth[next] else {
                return Ok(None);
            };
            if depth <= base {
                break;
            }
            if self.analysis.label[next] {
                return Ok(None);
            }
            let insn = &self.code[next];
            if depth == base + 2
                && let Instruction::DefineField(name) = *insn
            {
                fields.push((next, name));
                if fields.len() > 16 {
                    return Ok(None);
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
                    return Ok(None);
                }
                break;
            }
        }
        let min_fields = if allow_single { 1 } else { 2 };
        if fields.len() < min_fields {
            return Ok(None);
        }
        let mut keys = Vec::with_capacity(fields.len());
        for &(_, name) in &fields {
            let key = self.name_key(name)?;
            let oxide_core::heap::atom::KeyKind::String(atom) = key.kind() else {
                return Ok(None);
            };
            if keys.contains(&atom) {
                return Ok(None);
            }
            keys.push(atom);
        }
        for (slot, &(at, _)) in fields.iter().enumerate() {
            self.literal_field_slots.insert(at, slot as u32);
        }
        Ok(Some((fields.len() as u8, fields.last().unwrap().0)))
    }

    /// The `DefineField`s that fill the object literal created at `pc`: the
    /// slot count `NewObject` reserves.
    fn literal_slots(&self, pc: usize) -> u32 {
        let Some(depth) = self.analysis.depth[pc] else {
            return 0;
        };
        let mut slots = 0;
        for next in pc + 1..self.code.len() {
            let Some(at) = self.analysis.depth[next] else {
                break;
            };
            if at <= depth {
                break;
            }
            if at == depth + 2 && matches!(self.code[next], Instruction::DefineField(_)) {
                slots += 1;
            }
        }
        slots
    }

    // ---- the unit ----

    fn finish(
        mut self,
        parent: Option<&Layout>,
        children: Vec<CodeUnitId>,
    ) -> Result<(CodeUnit, Vec<CoreValue>), LowerError> {
        for &(at, target) in &self.fixups {
            let label = self.labels[target]
                .ok_or_else(|| LowerError::Internal(format!("jump to {target} has no label")))?;
            self.builder.patch_target(at, label);
        }
        // A jump that writes a depth in the spill scope reaches its target
        // through a stub that stores the register first.
        for index in 0..self.store_stubs.len() {
            let (at, register, temp, target) = self.store_stubs[index];
            let label = self.labels[target]
                .ok_or_else(|| LowerError::Internal(format!("jump to {target} has no label")))?;
            let origin = self.origins[at as usize];
            let start = self.builder.pc();
            let (spill, slot) = self.spill_slot(temp)?;
            self.builder
                .ab_int(Opcode::StoreSlot, register, spill, slot);
            self.builder.jump(Opcode::Jmp, label);
            self.origins.extend([origin, origin]);
            self.builder.patch_target(at, start);
        }
        // An exception leaving an iterator record's range closes
        // the iterator (unless it is done) and propagates. Each record gets a
        // stub after the code, reached through its own handler entry.
        let mut stubs = vec![None; self.analysis.catches.len()];
        let catches = self.analysis.catches.clone();
        for (region, catch) in catches.iter().enumerate() {
            if !catch.iterator {
                continue;
            }
            let depth = catch.marker_depth as usize;
            let start = self.builder.pc();
            // A record in the spill scope is copied into scratch registers.
            let record = if self.spilled(depth + 2) {
                let run = self.temp_base + self.layout.temp_registers + 1;
                self.pc = catch.opened_at;
                for index in 0..3 {
                    self.mov(run + index as u32, self.temp(depth + index))?;
                }
                Self::r8(run)?
            } else {
                Self::r8(self.temp(depth))?
            };
            let thrown = if self.spilled(depth + 3) {
                Self::r8(self.temp_base + self.layout.temp_registers + 4)?
            } else {
                self.max_scratch = self.max_scratch.max(catch.marker_depth + 4);
                Self::r8(self.temp(depth + 3))?
            };
            // The stub runs in the regions that enclose the record.
            self.builder.ab(Opcode::IterCloseThrow, record, thrown);
            self.origins.push(catch.opened_at);
            self.builder.a(Opcode::Throw, thrown);
            self.origins.push(catch.opened_at);
            stubs[region] = Some((start, u16::from(thrown)));
        }
        // A catch whose value lands in the spill scope is reached through a
        // stub that stores it.
        for (region, catch) in self.analysis.catches.iter().enumerate() {
            let depth = catch.marker_depth as usize;
            if catch.iterator || !self.spilled(depth) {
                continue;
            }
            let target = self.labels[catch.target]
                .ok_or_else(|| LowerError::Internal("catch target has no label".into()))?;
            let register = Self::r8(self.temp_base + self.layout.temp_registers + 1)?;
            let (spill, slot) = self.spill_slot(self.temp(depth))?;
            let start = self.builder.pc();
            self.builder
                .ab_int(Opcode::StoreSlot, register, spill, slot);
            self.builder.jump(Opcode::Jmp, target);
            self.origins.extend([catch.target, catch.target]);
            stubs[region] = Some((start, u16::from(register)));
        }
        let handlers = self.handlers(&stubs)?;
        for handler in handlers {
            self.builder.handler(handler);
        }

        let metadata = self.function.metadata();
        let register_count = if self.layout.temp_registers == u32::MAX {
            self.temp_base + self.analysis.max_depth.max(self.max_scratch)
        } else {
            self.temp_base + self.layout.temp_registers + SCRATCH
        };
        let register_count = u16::try_from(register_count)
            .map_err(|_| LowerError::unsupported("functions with more than 65535 registers"))?;
        let class_constructor = self
            .code
            .iter()
            .any(|instruction| matches!(instruction, Instruction::CheckCtor));
        let mut unit_flags = 0;
        if metadata.strict {
            unit_flags |= flags::STRICT;
        }
        match metadata.constructor_kind {
            ConstructorKind::Base => unit_flags |= flags::CONSTRUCTOR,
            ConstructorKind::Derived => unit_flags |= flags::CONSTRUCTOR | flags::DERIVED,
            ConstructorKind::None => {}
        }
        if class_constructor {
            unit_flags |= flags::CLASS_CONSTRUCTOR;
        }
        if self.layout.new_target.is_some() {
            unit_flags |= flags::NEW_TARGET;
        }
        match metadata.function_kind {
            FunctionKind::Normal => {}
            FunctionKind::Generator => unit_flags |= flags::GENERATOR,
            FunctionKind::Async => unit_flags |= flags::ASYNC,
            FunctionKind::AsyncGenerator => unit_flags |= flags::GENERATOR | flags::ASYNC,
        }
        if metadata.has_prototype && !class_constructor {
            unit_flags |= flags::PROTOTYPE;
        }
        if self.is_script {
            unit_flags |= flags::SCRIPT;
        }
        if metadata.is_module {
            unit_flags |= flags::MODULE;
        }
        if self.is_script && metadata.eval_kind != EvalKind::None {
            unit_flags |= flags::EVAL;
        }
        if self.code.iter().any(|instruction| {
            matches!(
                instruction,
                Instruction::Arguments(_)
                    | Instruction::Rest(_)
                    | Instruction::InitDerivedConstructor
            )
        }) {
            unit_flags |= flags::ARGUMENTS;
        }
        if metadata.class_private_brand {
            unit_flags |= flags::BRAND;
        }
        if self.perceus.unit_perceus_unique {
            unit_flags |= flags::PERCEUS_UNIQUE;
        }
        if self.perceus.unit_perceus_ctor {
            unit_flags |= flags::PERCEUS_CTOR;
        }
        let this_slots = if metadata.constructor_kind == ConstructorKind::Base {
            self.this_keys.len() as u16
        } else {
            0
        };
        let name_atom = match self.function.func_name() {
            Some(name) if !name.is_empty() => Some(name.clone()),
            _ => self.inferred_name.clone(),
        };
        let name_atom = match name_atom {
            Some(name) => Some(self.atom_value(&name)?.as_string().ok_or_else(|| {
                LowerError::Internal("a function name atom is not a string".into())
            })?),
            _ => None,
        };
        let source = match &mut self.tree.sources {
            Some(sources) => sources.next().flatten(),
            None => self
                .function
                .debug()
                .and_then(|debug| debug.source.as_deref())
                .map(Box::from),
        }
        .filter(|_| !self.is_script);
        let captures = self.captures(parent)?;
        let name = self
            .function
            .func_name()
            .map(|name| match name.flat_latin1() {
                Some(bytes) if bytes.is_ascii() => {
                    String::from_utf8(bytes.to_vec()).expect("ASCII is UTF-8")
                }
                _ => String::from_utf16_lossy(&string_units(name)),
            })
            .unwrap_or_default();
        let filename = self
            .function
            .debug()
            .map(|debug| match &self.tree.filename {
                Some((string, converted)) if string.same_representation(&debug.filename) => {
                    converted.clone()
                }
                _ => {
                    let converted = std::rc::Rc::<str>::from(debug.filename.to_utf8_lossy());
                    self.tree.filename = Some((debug.filename.clone(), converted.clone()));
                    converted
                }
            });
        let packed_schemas = if !self.packed_schemas_used.is_empty() {
            let ts_schemas = self.function.ts_schemas();
            let mut descs = Vec::with_capacity(self.packed_schemas_used.len());
            for &global_idx in &self.packed_schemas_used {
                let schema = &ts_schemas[usize::from(global_idx)];
                let mut keys = Vec::with_capacity(schema.fields.len());
                let mut types = Vec::with_capacity(schema.fields.len());
                for (field_name, field_ty) in &schema.fields {
                    let atom = if field_name.is_ascii() {
                        self.runtime
                            .heap_mut()
                            .intern_latin1(field_name.as_bytes())?
                    } else {
                        let units: Vec<u16> = field_name.encode_utf16().collect();
                        self.runtime.heap_mut().intern_units(&units)?
                    };
                    keys.push(atom);
                    types.push(field_ty.packed_field_type());
                }
                descs.push(PackedSchemaDesc {
                    keys: keys.into_boxed_slice(),
                    types: types.into_boxed_slice(),
                });
            }
            descs
        } else {
            Vec::new()
        };
        let positions = self.positions(self.builder.pc() as usize);
        self.builder.mark_back_edges();
        let mut unit = self.builder.finish(UnitLayout {
            register_count,
            parameter_count: metadata.argument_count,
            local_count: self.layout.coalesced.physical_count
                + u16::from(self.layout.new_target.is_some()),
            flags: unit_flags,
            borrow_args: self.perceus.unit_borrow_args,
            perceus_flags: self.perceus.unit_perceus_flags,
            this_slots,
            constant_count: self.pool.len() as u32,
            spill_register: self.layout.spill.map(|(register, _)| register as u16),
            spill_slots: match self.layout.spill {
                Some((_, slots)) => u16::try_from(slots).map_err(|_| {
                    LowerError::unsupported("functions with more than 65535 spill slots")
                })?,
                None => 0,
            },
            children,
            captures,
            name,
            name_atom,
            length: metadata.defined_argument_count,
            source,
            filename,
            packed_schemas,
        });
        unit.debug.positions = positions;
        unit.debug.definition = self
            .function
            .debug()
            .and_then(|debug| debug.pc2line.as_ref())
            .and_then(|table| table.definition.one_based());
        unit.direct_eval_sites = self.direct_eval_sites.into();
        let tree = &mut *self.tree;
        tree.analyses.push(self.analysis);
        tree.livenesses.push(self.liveness);
        let scratch = &mut tree.lowering;
        self.labels.clear();
        scratch.labels = self.labels;
        self.name_keys.clear();
        scratch.name_keys = self.name_keys;
        self.local_keys.clear();
        scratch.local_keys = self.local_keys;
        self.fixups.clear();
        scratch.fixups = self.fixups;
        self.origins.clear();
        scratch.origins = self.origins;
        self.stack.clear();
        scratch.stack = self.stack;
        Ok((unit, self.pool))
    }

    /// The source position of each emitted instruction, from the front
    /// end's table for the instruction it lowers, one entry per change.
    fn positions(&self, len: usize) -> Box<[oxide_core::bytecode::SourcePosition]> {
        let Some(table) = self
            .function
            .debug()
            .and_then(|debug| debug.pc2line.as_ref())
        else {
            return Box::new([]);
        };
        // The entries are sorted by pc and the origins rise but for the
        // stubs at the end: walk forward, and search again on a step back.
        let entries = &table.entries;
        let mut positions: Vec<oxide_core::bytecode::SourcePosition> =
            Vec::with_capacity(entries.len() + 1);
        let mut after = 0;
        let mut previous = 0;
        for (pc, &origin) in self.origins.iter().take(len).enumerate() {
            let origin = origin as u32;
            if origin < previous {
                after = entries.partition_point(|entry| entry.pc <= origin);
            } else {
                while entries.get(after).is_some_and(|entry| entry.pc <= origin) {
                    after += 1;
                }
            }
            previous = origin;
            let position = after
                .checked_sub(1)
                .map_or(table.definition, |at| table.entries[at].position);
            let Some((line, column)) = position.one_based() else {
                continue;
            };
            if positions
                .last()
                .is_some_and(|last| (last.line, last.column) == (line, column))
            {
                continue;
            }
            positions.push(oxide_core::bytecode::SourcePosition {
                pc: pc as u32,
                line,
                column,
            });
        }
        positions.into()
    }

    fn captures(&self, parent: Option<&Layout>) -> Result<Vec<Capture>, LowerError> {
        self.function
            .closure_variables()
            .iter()
            .map(|variable| {
                let register = |index: u32| {
                    u16::try_from(index).map_err(|_| {
                        LowerError::unsupported("functions with more than 65535 registers")
                    })
                };
                Ok(match variable.source {
                    ClosureSource::ParentLocal(local) => {
                        let parent = parent.ok_or_else(|| {
                            LowerError::Internal("a script local captured".into())
                        })?;
                        let local = parent.local(local);
                        if local >= SPILLED {
                            Capture::Slot(register(local - SPILLED)?)
                        } else {
                            Capture::Register(register(local)?)
                        }
                    }
                    ClosureSource::ParentArgument(argument) => {
                        Capture::Register(register(1 + u32::from(argument))?)
                    }
                    ClosureSource::ParentClosure(index) => Capture::Outer(index),
                    // A module's bindings are cells its record supplies.
                    ClosureSource::Global
                    | ClosureSource::GlobalDeclaration
                    | ClosureSource::ParentGlobal(_)
                    | ClosureSource::ModuleDeclaration
                    | ClosureSource::ModuleImport
                    | ClosureSource::ModuleImportCollision
                    | ClosureSource::ModuleImportMeta => Capture::None,
                    _ => return Err(LowerError::unsupported("direct eval bindings")),
                })
            })
            .collect()
    }

    /// One handler entry per run of register instructions inside a catch
    /// region, innermost regions first.
    ///
    /// One pass over the instructions keeps the regions open at the current
    /// one, outermost first, each with the instruction its run started at; a
    /// region's position in that stack is its nesting.
    fn handlers(&self, stubs: &[Option<(u32, u16)>]) -> Result<Vec<Handler>, LowerError> {
        let mut destinations = Vec::with_capacity(self.analysis.catches.len());
        for (region, catch) in self.analysis.catches.iter().enumerate() {
            destinations.push(match stubs[region] {
                Some(stub) => stub,
                None => {
                    let target = self.labels[catch.target]
                        .ok_or_else(|| LowerError::Internal("catch target has no label".into()))?;
                    let register =
                        u16::try_from(self.temp(catch.marker_depth as usize)).map_err(|_| {
                            LowerError::unsupported("functions with more than 65535 registers")
                        })?;
                    (target, register)
                }
            });
        }
        let mut entries = Vec::new();
        let mut open: Vec<(u32, u32)> = Vec::new();
        let mut close = |open: &mut Vec<(u32, u32)>, keep: usize, end: u32| {
            while open.len() > keep {
                let (region, start) = open.pop().expect("an open region");
                let (target, register) = destinations[region as usize];
                entries.push((
                    open.len(),
                    Handler {
                        start,
                        end,
                        target,
                        register,
                    },
                ));
            }
        };
        let mut entered = Vec::new();
        for (at, &origin) in self.origins.iter().enumerate() {
            let innermost = self
                .analysis
                .regions
                .get(origin)
                .copied()
                .unwrap_or(analysis::NO_REGION);
            if open.last().map(|&(region, _)| region) == Some(innermost)
                || (open.is_empty() && innermost == analysis::NO_REGION)
            {
                continue;
            }
            // The regions active here, innermost first, down to the first
            // one already open: those above it close, these open.
            entered.clear();
            let mut keep = 0;
            for (region, catch) in self.analysis.chain(origin) {
                let level = catch.level as usize;
                if open.get(level).is_some_and(|&(open, _)| open == region) {
                    keep = level + 1;
                    break;
                }
                entered.push(region);
            }
            close(&mut open, keep, at as u32);
            open.extend(entered.iter().rev().map(|&region| (region, at as u32)));
        }
        close(&mut open, 0, self.origins.len() as u32);
        entries.sort_by_key(|&(nesting, handler)| (std::cmp::Reverse(nesting), handler.start));
        Ok(entries.into_iter().map(|(_, handler)| handler).collect())
    }
}
