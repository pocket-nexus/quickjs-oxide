//! Direct Register HIR -> `oxide_core::CodeUnit` and `ModuleSource` backend.
//!
//! Functions are lowered child-first and each [`HirFunction`] is dropped
//! immediately after its [`CodeUnit`] is published. Parents pass only a compact
//! [`ParentCaptureSummary`] and optional inferred child name down to children,
//! keeping peak compile memory bounded.

mod alloc;
mod dead_close;
#[cfg(test)]
mod dead_close_tests;
mod defer_cell;
#[cfg(test)]
mod defer_cell_tests;
#[cfg(test)]
mod ic_tests;
mod opt;
#[cfg(test)]
pub(crate) mod run_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod window_tests;

use std::fmt;
use std::rc::Rc;

use oxide_core::bytecode::builder::UnitLayout;
use oxide_core::bytecode::{
    Capture, CodeBuilder, CodeUnit, CodeUnitId, Handler, Insn, Opcode, SourcePosition,
    ValidateError, flags,
};
use oxide_core::vm::compile::Compiler;
use oxide_core::{
    FxHashMap, FxHashSet, HeapError, ObjectId, PropertyKey, StringId, Value as CoreValue,
};

use self::alloc::{Allocation, FrameLayout, FrameSpec, NO_LOC, SCRATCH, SPILLED};
use self::defer_cell::DeferredCells;
#[cfg(test)]
use self::opt::inferred_child_names;
use self::opt::{
    DirectStoreTarget, LoweringPlan, MAX_MAP_SCRATCH_CAP, MAX_SCRATCH_CAP, MAX_SMALL_SCRATCH_CAP,
    PlanScratch, PureDef, fill_named_children, recycle_vec, shrink_map_if_oversized,
    shrink_set_if_oversized, shrink_vec_if_oversized,
};
use crate::engine::compiler::CompileTreeError;
use crate::engine::compiler::hir::{
    BinaryOp, BlockId, ClosureSource, ClosureVariableKind, ClosureVariableName, CmpOp,
    ConstructorKind, DebugInfoMode, DefineMethodKind, EvalKind, ExecutionKind, FunctionId,
    FunctionKind, HirConstant, HirFunction, HirInsn, HirOp, HirRegionKind, HirTerminator, HirTree,
    IterVar, LexerCheckpoint, ParentCaptureSummary, PrivateSource, RegionId, UnaryOp, VReg,
    VRegRange,
};
use crate::engine::compiler::lazy_parse::{self, LazyCompilationState};
use crate::engine::compiler::module::{
    ModuleExportTarget, ModuleImportName, ModuleLinkInitializerValue, ModuleTables,
};
use crate::engine::value::{JsString, PrimitiveValue};
use crate::source::coordinates::QuickJsSourceIndex;
use crate::source::{QuickJsSourceLocator, SourceOffset};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LowerError {
    Unsupported(String),
    Syntax(String),
    Internal(String),
    Heap(HeapError),
    Invalid(ValidateError),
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
            LowerError::Invalid(error) => write!(f, "{error}"),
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
        if error.kind == oxide_core::bytecode::ValidateErrorKind::OutOfMemory {
            LowerError::Heap(HeapError::OutOfMemory)
        } else {
            LowerError::Invalid(error)
        }
    }
}

/// A script lowered and instantiated on the core.
pub(crate) struct LoweredScript {
    pub(crate) root: CodeUnitId,
    /// The script's function object (unrooted; caller must root before next allocation).
    pub(crate) function: ObjectId,
}

#[cfg(test)]
pub(crate) fn lower_script(
    runtime: &mut oxide_core::Runtime,
    source: &str,
) -> Result<LoweredScript, LowerError> {
    let source_text = crate::source::text::SourceText::from_utf8(source);
    crate::engine::compiler::compile_script_source_into(
        &mut runtime.compiler(),
        &source_text,
        crate::engine::compiler::DEFAULT_EVAL_FILENAME,
        DebugInfoMode::Full,
    )
    .map_err(|e| match e {
        CompileTreeError::Front(e) => {
            if e.kind() == crate::engine::api::error::ErrorKind::Syntax {
                LowerError::Syntax(e.message().to_owned())
            } else {
                LowerError::Internal(e.to_string())
            }
        }
        CompileTreeError::Lower(e) => e,
    })
}

/// Lowers a resolved Pass-1 outline [`HirTree`] (script or eval) by
/// materializing, resolving, verifying, lowering, and immediately dropping
/// one full [`HirFunction`] at a time.
pub(crate) fn lower_streaming_tree_into(
    runtime: &mut Compiler<'_>,
    mut tree: HirTree<'_>,
    debug_info: DebugInfoMode,
) -> Result<LoweredScript, CompileTreeError> {
    let (lowered, _) = lower_streaming_tree_inner(runtime, &mut tree, debug_info, None)?;
    Ok(lowered)
}

/// Lowers a resolved Pass-1 outline module [`HirTree`] by materializing and
/// dropping one full [`HirFunction`] at a time, returning the core
/// `ModuleSource` and root [`CodeUnitId`].
pub(crate) fn lower_streaming_module_into(
    runtime: &mut Compiler<'_>,
    mut tree: HirTree<'_>,
    debug_info: DebugInfoMode,
) -> Result<(oxide_core::vm::module::ModuleSource, CodeUnitId), CompileTreeError> {
    lower_module(runtime, &mut tree, debug_info, None)
}

pub(super) fn lower_lazy_script(
    runtime: &mut Compiler<'_>,
    state: &Rc<LazyCompilationState>,
) -> Result<LoweredScript, CompileTreeError> {
    let (lowered, _) = lower_streaming_tree_inner(
        &mut runtime.transient(),
        &mut state.tree.borrow_mut(),
        DebugInfoMode::Full,
        Some(state),
    )?;
    Ok(lowered)
}

pub(super) fn lower_lazy_module(
    runtime: &mut Compiler<'_>,
    state: &Rc<LazyCompilationState>,
) -> Result<(oxide_core::vm::module::ModuleSource, CodeUnitId), CompileTreeError> {
    lower_module(
        &mut runtime.transient(),
        &mut state.tree.borrow_mut(),
        DebugInfoMode::Full,
        Some(state),
    )
}

fn lower_module(
    runtime: &mut Compiler<'_>,
    tree: &mut HirTree<'_>,
    debug_info: DebugInfoMode,
    lazy: Option<&Rc<LazyCompilationState>>,
) -> Result<(oxide_core::vm::module::ModuleSource, CodeUnitId), CompileTreeError> {
    use oxide_core::vm::module as core;

    let root_skel = tree.func(0);
    let has_top_level_await = root_skel.outline.as_deref().is_some_and(|o| o.has_await);
    let bindings: Vec<core::ModuleBinding> = root_skel
        .closure_variables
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

    let (lowered, root_child_ids) = lower_streaming_tree_inner(runtime, tree, debug_info, lazy)?;

    let ir_module = tree.module.take().ok_or_else(|| {
        CompileTreeError::Front(crate::engine::api::error::Error::internal(
            "module compiler produced no module record",
        ))
    })?;
    if lazy.is_some() {
        tree.module = Some(ir_module.for_children());
    }
    let tables =
        crate::engine::compiler::module::finish_module_tables(has_top_level_await, ir_module)
            .map_err(CompileTreeError::Front)?;

    let child_ordinal_by_id: FxHashMap<FunctionId, u32> = root_child_ids
        .iter()
        .enumerate()
        .map(|(ordinal, &child_id)| (child_id, ordinal as u32))
        .collect();
    let initializers: Vec<core::ModuleInitializer> = tables
        .link_initializers
        .iter()
        .map(|initializer| core::ModuleInitializer {
            binding: initializer.closure_index,
            function: match initializer.value {
                ModuleLinkInitializerValue::Undefined => None,
                ModuleLinkInitializerValue::Function {
                    child,
                    inferred_name,
                    ..
                } => Some((
                    *child_ordinal_by_id
                        .get(&child)
                        .expect("module initializer child must exist in root children"),
                    inferred_name.is_some(),
                )),
            },
        })
        .collect();

    let source = build_core_module_source(lowered.function, bindings, initializers, &tables);
    Ok((source, lowered.root))
}

fn lower_streaming_tree_inner(
    runtime: &mut Compiler<'_>,
    tree: &mut HirTree<'_>,
    debug_info: DebugInfoMode,
    lazy: Option<&Rc<LazyCompilationState>>,
) -> Result<(LoweredScript, Vec<FunctionId>), CompileTreeError> {
    if let Some(state) = lazy {
        return lower_entry(
            runtime,
            tree,
            &state.source,
            Some(&state.index()),
            TreeCache::for_resume(state, 0),
            false,
            None,
            None,
        );
    }
    let source = std::mem::replace(
        &mut tree.source,
        std::borrow::Cow::Owned(crate::source::text::SourceText::from_utf8("")),
    );
    let source_index = if debug_info == DebugInfoMode::StripDebug {
        None
    } else {
        Some(
            QuickJsSourceLocator::from_bytes(source.raw_bytes())
                .index()
                .map_err(|e| CompileTreeError::Lower(LowerError::Internal(e.to_string())))?,
        )
    };
    let filename = if debug_info == DebugInfoMode::StripDebug {
        None
    } else {
        Some(Rc::<str>::from(tree.filename.to_utf8_lossy()))
    };
    let cache = TreeCache {
        debug_info,
        filename,
        ..TreeCache::default()
    };
    lower_entry(
        runtime,
        tree,
        &source,
        source_index.as_ref(),
        cache,
        false,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn lower_entry(
    runtime: &mut Compiler<'_>,
    tree: &mut HirTree<'_>,
    source: &crate::source::text::SourceText,
    source_index: Option<&QuickJsSourceIndex<'_>>,
    mut cache: TreeCache,
    ancestor_eval: bool,
    parent: Option<&ParentCaptureSummary>,
    inferred_name: Option<JsString>,
) -> Result<(LoweredScript, Vec<FunctionId>), CompileTreeError> {
    let mark = runtime.heap_mut().roots().mark();
    let result = (|| {
        let mut constants = FxHashMap::default();
        let mut root_child_ids = Vec::new();
        let root = lower_streaming_node(
            runtime,
            tree,
            cache.entry,
            ancestor_eval,
            parent,
            inferred_name,
            source,
            source_index,
            &mut cache,
            &mut constants,
            Some(&mut root_child_ids),
        )?;
        let order = runtime.units().tree(root);
        let tables: Vec<&[CoreValue]> = order.iter().map(|id| constants[id].as_slice()).collect();
        let function = runtime
            .instantiate(root, &tables)
            .map_err(|e| CompileTreeError::Lower(LowerError::from(e)))?;
        // The standalone adapter cannot fail after instantiate succeeds.
        if let Some(state) = &cache.lazy {
            #[cfg(test)]
            if cache.entry != 0 && lazy_parse::FAIL_INSTALL.replace(false) {
                return Err(CompileTreeError::Lower(LowerError::Heap(
                    HeapError::OutOfMemory,
                )));
            }
            state.on_commit(tree, &cache.completed);
        }
        Ok((LoweredScript { root, function }, root_child_ids))
    })();
    runtime.heap_mut().roots().truncate(mark);
    result
}

/// Lowers a resolved [`HirTree`] (script or eval) directly into `runtime`,
/// dropping each [`HirFunction`] as soon as its [`CodeUnit`] is published.
#[cfg(test)]
pub(crate) fn lower_hir_tree_into(
    runtime: &mut Compiler<'_>,
    mut tree: HirTree<'_>,
    debug_info: DebugInfoMode,
) -> Result<LoweredScript, LowerError> {
    let source = std::mem::replace(
        &mut tree.source,
        std::borrow::Cow::Owned(crate::source::text::SourceText::from_utf8("")),
    );
    let source_index = if debug_info == DebugInfoMode::StripDebug {
        None
    } else {
        Some(
            QuickJsSourceLocator::from_bytes(source.raw_bytes())
                .index()
                .map_err(|e| LowerError::Internal(e.to_string()))?,
        )
    };
    let filename = if debug_info == DebugInfoMode::StripDebug {
        None
    } else {
        Some(Rc::<str>::from(tree.filename.to_utf8_lossy()))
    };
    let mut cache = TreeCache {
        debug_info,
        filename,
        ..TreeCache::default()
    };

    let mark = runtime.heap_mut().roots().mark();
    let result = (|| {
        let mut constants = FxHashMap::default();
        let root = lower_tree_node(
            runtime,
            &mut tree,
            0,
            None,
            None,
            &source,
            source_index.as_ref(),
            &mut cache,
            &mut constants,
        )?;
        let order = runtime.units().tree(root);
        let tables: Vec<&[CoreValue]> = order.iter().map(|id| constants[id].as_slice()).collect();
        let function = runtime.instantiate(root, &tables)?;
        Ok(LoweredScript { root, function })
    })();
    runtime.heap_mut().roots().truncate(mark);
    result
}

/// Lowers a resolved module [`HirTree`] + [`ModuleTables`] directly into
/// `runtime`, returning the core `ModuleSource` and root [`CodeUnitId`].
#[cfg(test)]
pub(crate) fn lower_hir_module_into(
    runtime: &mut Compiler<'_>,
    tree: HirTree<'_>,
    tables: ModuleTables,
    debug_info: DebugInfoMode,
) -> Result<(oxide_core::vm::module::ModuleSource, CodeUnitId), LowerError> {
    use oxide_core::vm::module as core;

    // Extract root module metadata BEFORE `lower_hir_tree_into` consumes & drops the root HIR.
    let root_hir = tree.func(0);
    let bindings: Vec<core::ModuleBinding> = root_hir
        .closure_variables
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
    let child_of = |constant: u32| {
        root_hir.constants[..constant as usize]
            .iter()
            .filter(|c| matches!(c, HirConstant::Child(_)))
            .count() as u32
    };
    let initializers: Vec<core::ModuleInitializer> = tables
        .link_initializers
        .iter()
        .map(|initializer| core::ModuleInitializer {
            binding: initializer.closure_index,
            function: match initializer.value {
                ModuleLinkInitializerValue::Undefined => None,
                ModuleLinkInitializerValue::Function {
                    constant,
                    inferred_name,
                    ..
                } => Some((child_of(constant), inferred_name.is_some())),
            },
        })
        .collect();

    let lowered = lower_hir_tree_into(runtime, tree, debug_info)?;
    let source = build_core_module_source(lowered.function, bindings, initializers, &tables);
    Ok((source, lowered.root))
}

fn build_core_module_source(
    function: ObjectId,
    bindings: Vec<oxide_core::vm::module::ModuleBinding>,
    initializers: Vec<oxide_core::vm::module::ModuleInitializer>,
    tables: &ModuleTables,
) -> oxide_core::vm::module::ModuleSource {
    use oxide_core::vm::module as core;

    let text = |string: &JsString| String::from_utf16_lossy(&string_units(string));
    let import_name = |name: &ModuleImportName| match name {
        ModuleImportName::Name(name) => Some(text(name)),
        ModuleImportName::Namespace => None,
    };
    let requests = tables
        .requested_modules
        .iter()
        .map(|request| core::ModuleRequest {
            specifier: text(&request.specifier),
            attributes: request
                .attributes
                .effective()
                .unwrap_or(&[])
                .iter()
                .map(|attr| (text(&attr.key), text(&attr.value)))
                .collect(),
        })
        .collect();
    let imports = tables
        .imports
        .iter()
        .map(|import| core::ModuleImport {
            request: import.request.0,
            name: import_name(&import.import_name),
            binding: import.closure_index,
        })
        .collect();
    let exports = tables
        .exports
        .iter()
        .map(|export| core::ModuleExport {
            name: text(&export.export_name),
            target: match &export.target {
                ModuleExportTarget::Local { closure_index } => {
                    core::ExportTarget::Local(*closure_index)
                }
                ModuleExportTarget::Indirect {
                    request,
                    import_name: name,
                } => core::ExportTarget::Indirect {
                    request: request.0,
                    name: import_name(name),
                },
            },
        })
        .collect();
    let star_exports = tables.star_exports.iter().map(|s| s.request.0).collect();

    core::ModuleSource::Compiled {
        function,
        tables: core::ModuleTables {
            bindings,
            requests,
            imports,
            exports,
            star_exports,
            initializers,
            has_top_level_await: tables.has_top_level_await,
        },
        import_meta: Vec::new(),
    }
}

#[cfg(feature = "test262-host")]
pub(crate) fn tree_has_import_call(units: oxide_core::Units<'_>, root: CodeUnitId) -> bool {
    units.tree(root).into_iter().any(|unit| {
        units
            .get(unit)
            .code
            .iter()
            .any(|insn| insn.op == Opcode::ImportCall)
    })
}

/// Reusable scratch vectors across functions in one compilation tree to avoid
/// per-function heap churn on multi-thousand-function scripts.
///
/// Every buffer is strictly scoped to one compilation tree (no global state,
/// no cross-function references) and capped on recycle so a single large
/// function never pins oversized allocations across subsequent small functions.
#[derive(Default)]
struct LowerScratch {
    plan: LoweringPlan,
    plan_scratch: PlanScratch,
    rpo: Vec<BlockId>,
    rpo_seen: Vec<bool>,
    rpo_succ_buf: Vec<BlockId>,
    rpo_stack: Vec<(BlockId, usize, usize)>,
    block_pc: Vec<Option<u32>>,
    fixups: Vec<(u32, BlockId)>,
    block_head_exit: Vec<BlockId>,
    origin_sites: Vec<u32>,
    origin_regions: Vec<RegionId>,
    checked: FxHashSet<u32>,
    literal_creator_pc: FxHashMap<(BlockId, usize), u32>,
    pool_index: Vec<u32>,
    name_keys: Vec<Option<PropertyKey>>,
    local_keys: Vec<Option<PropertyKey>>,
    child_ordinal: Vec<u32>,
    this_keys: FxHashSet<u32>,
    store_stubs: Vec<(u32, u8, u32, BlockId)>,
    moves: Vec<(u32, u32)>,
    pure_loads: Vec<(u32, PureDef)>,
    const_vals: Vec<CoreValue>,
    positions: Vec<SourcePosition>,
    region_dest: Vec<Option<(u32, u16)>>,
    region_used: Vec<bool>,
    handler_entries: Vec<(usize, Handler)>,
    handler_open: Vec<(RegionId, u32)>,
    handler_chain: Vec<RegionId>,
    captured_arguments: Vec<bool>,
    captured_locals: Vec<bool>,
    child_is_anon: Vec<bool>,
    named_children: Vec<bool>,
    inferred_name_scratch: Vec<u32>,
}

#[cfg(test)]
impl LowerScratch {
    fn assert_capacities_bounded(&self) {
        assert!(self.plan.max_retained_vec_capacity() <= MAX_SCRATCH_CAP);
        assert!(self.plan.max_retained_map_capacity() <= MAX_MAP_SCRATCH_CAP);
        assert!(self.plan_scratch.max_retained_capacity() <= MAX_SCRATCH_CAP);
        for (name, cap) in [
            ("rpo", self.rpo.capacity()),
            ("rpo_seen", self.rpo_seen.capacity()),
            ("rpo_succ_buf", self.rpo_succ_buf.capacity()),
            ("block_pc", self.block_pc.capacity()),
            ("fixups", self.fixups.capacity()),
            ("block_head_exit", self.block_head_exit.capacity()),
            ("origin_sites", self.origin_sites.capacity()),
            ("origin_regions", self.origin_regions.capacity()),
            ("pool_index", self.pool_index.capacity()),
            ("name_keys", self.name_keys.capacity()),
            ("local_keys", self.local_keys.capacity()),
            ("child_ordinal", self.child_ordinal.capacity()),
            ("positions", self.positions.capacity()),
            ("child_is_anon", self.child_is_anon.capacity()),
            ("named_children", self.named_children.capacity()),
            (
                "inferred_name_scratch",
                self.inferred_name_scratch.capacity(),
            ),
        ] {
            assert!(
                cap <= MAX_SCRATCH_CAP,
                "LowerScratch.{name} retained capacity {cap} > {MAX_SCRATCH_CAP}"
            );
        }
        for (name, cap) in [
            ("rpo_stack", self.rpo_stack.capacity()),
            ("store_stubs", self.store_stubs.capacity()),
            ("moves", self.moves.capacity()),
            ("pure_loads", self.pure_loads.capacity()),
            ("const_vals", self.const_vals.capacity()),
            ("region_dest", self.region_dest.capacity()),
            ("region_used", self.region_used.capacity()),
            ("handler_entries", self.handler_entries.capacity()),
            ("handler_open", self.handler_open.capacity()),
            ("handler_chain", self.handler_chain.capacity()),
            ("captured_arguments", self.captured_arguments.capacity()),
            ("captured_locals", self.captured_locals.capacity()),
        ] {
            assert!(
                cap <= MAX_SMALL_SCRATCH_CAP,
                "LowerScratch.{name} retained capacity {cap} > {MAX_SMALL_SCRATCH_CAP}"
            );
        }
        for (name, cap) in [
            ("checked", self.checked.capacity()),
            ("literal_creator_pc", self.literal_creator_pc.capacity()),
            ("this_keys", self.this_keys.capacity()),
        ] {
            assert!(
                cap <= MAX_MAP_SCRATCH_CAP,
                "LowerScratch.{name} retained capacity {cap} > {MAX_MAP_SCRATCH_CAP}"
            );
        }
    }
}

/// Compute reverse-postorder of blocks reachable from `BlockId::ENTRY`,
/// matching [`HirFunction::reachable_rpo`] while reusing `LowerScratch`
/// buffers and releasing oversized working storage immediately after traversal.
fn compute_reachable_rpo(function: &HirFunction, scratch: &mut LowerScratch) -> Vec<BlockId> {
    let mut order = std::mem::take(&mut scratch.rpo);
    order.clear();
    let n = function.blocks.len();
    if n == 0 {
        return order;
    }
    if n == 1 {
        order.push(BlockId::ENTRY);
        return order;
    }

    order.reserve(n);
    scratch.rpo_seen.clear();
    scratch.rpo_seen.resize(n, false);
    scratch.rpo_succ_buf.clear();
    scratch.rpo_succ_buf.reserve(n * 2);
    scratch.rpo_stack.clear();
    scratch.rpo_stack.reserve(16);

    let seen = &mut scratch.rpo_seen;
    let succ_buf = &mut scratch.rpo_succ_buf;
    let stack = &mut scratch.rpo_stack;

    let push_succs = |bb: BlockId, succ_buf: &mut Vec<BlockId>| -> (usize, usize) {
        let start = succ_buf.len();
        let block = &function.blocks[bb.index()];
        block.term.for_each_succ(|s| succ_buf.push(s));
        let mut r = block.region;
        while !r.is_none() {
            let reg = function.regions[r.index()];
            if let HirRegionKind::Catch { handler } = reg.kind {
                succ_buf.push(handler);
            }
            r = reg.parent;
        }
        let end = succ_buf.len();
        let slice = &mut succ_buf[start..end];
        if slice.len() == 2 {
            if slice[0].0 < slice[1].0 {
                slice.swap(0, 1);
            }
        } else if slice.len() > 2 {
            slice.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        }
        (start, end)
    };

    seen[BlockId::ENTRY.index()] = true;
    let (s, e) = push_succs(BlockId::ENTRY, succ_buf);
    stack.push((BlockId::ENTRY, s, e));
    while let Some((bb, idx, end)) = stack.last_mut() {
        if *idx < *end {
            let next = succ_buf[*idx];
            *idx += 1;
            if !seen[next.index()] {
                seen[next.index()] = true;
                let (ns, ne) = push_succs(next, succ_buf);
                stack.push((next, ns, ne));
            }
        } else {
            let bb = *bb;
            stack.pop();
            order.push(bb);
        }
    }
    order.reverse();

    shrink_vec_if_oversized(&mut scratch.rpo_seen, MAX_SCRATCH_CAP);
    shrink_vec_if_oversized(&mut scratch.rpo_succ_buf, MAX_SCRATCH_CAP);
    shrink_vec_if_oversized(&mut scratch.rpo_stack, MAX_SMALL_SCRATCH_CAP);
    order
}

struct DirectChildState {
    id: FunctionId,
    captured_locals: Vec<u16>,
    unit: Option<CodeUnitId>,
    is_anonymous: bool,
}

/// Shared string/key cache and reusable scratch buffers across one tree.
#[derive(Default)]
struct TreeCache {
    lazy: Option<Rc<LazyCompilationState>>,
    entry: FunctionId,
    completed: Vec<FunctionId>,
    keys: FxHashMap<usize, (JsString, PropertyKey)>,
    atoms: FxHashMap<usize, (JsString, StringId)>,
    debug_info: DebugInfoMode,
    filename: Option<Rc<str>>,
    scratch: LowerScratch,
}

impl TreeCache {
    fn atom_value(
        &mut self,
        runtime: &mut Compiler<'_>,
        string: &JsString,
    ) -> Result<CoreValue, LowerError> {
        if let Some(&(_, atom)) = self.atoms.get(&string.address()) {
            return Ok(CoreValue::string(atom));
        }
        let heap = runtime.heap_mut();
        let atom = match string.flat_latin1() {
            Some(bytes) => heap.intern_latin1(bytes)?,
            None => heap.intern_units(&string_units(string))?,
        };
        self.atoms.insert(string.address(), (string.clone(), atom));
        Ok(CoreValue::string(atom))
    }

    fn for_resume(state: &Rc<LazyCompilationState>, entry: FunctionId) -> Self {
        Self {
            lazy: Some(state.clone()),
            entry,
            filename: Some(state.filename.clone()),
            ..Self::default()
        }
    }
}

/// Streaming child-first lowering: inspects ONLY `func_id`'s Pass-1 outline
/// (zero HIR blocks) to build `ParentCaptureSummary`, lowers & drops every
/// child first, then materializes, resolves, verifies, lowers, publishes, and
/// immediately drops ONLY `func_id`'s single full `HirFunction`.
#[allow(clippy::too_many_arguments)]
fn lower_streaming_node(
    runtime: &mut Compiler<'_>,
    tree: &mut HirTree<'_>,
    func_id: FunctionId,
    ancestor_eval: bool,
    parent_summary: Option<&ParentCaptureSummary>,
    inferred_name: Option<JsString>,
    source: &crate::source::text::SourceText,
    source_index: Option<&QuickJsSourceIndex<'_>>,
    cache: &mut TreeCache,
    constants: &mut FxHashMap<CodeUnitId, Vec<CoreValue>>,
    mut out_child_ids: Option<&mut Vec<FunctionId>>,
) -> Result<CodeUnitId, CompileTreeError> {
    if let Some(state) = &cache.lazy
        && func_id != cache.entry
        && lazy_parse::can_defer(tree.func(func_id))
    {
        let parent = parent_summary.expect("a deferred child has a parent");
        let function = tree.functions[func_id]
            .as_deref()
            .expect("uncommitted child");
        let flags = FuncOpFlags {
            has_pseudo_ops: function.outline.as_ref().is_some_and(|o| o.has_pseudo_ops),
            has_new_target: function.new_target_local.is_some()
                || function.outline.as_ref().is_some_and(|o| o.has_new_target),
            has_arguments_or_rest: function.arguments_local.is_some()
                || function.rest_parameter.is_some(),
            ..Default::default()
        };
        let state = state.clone();
        let layout = function_header(
            runtime,
            function,
            &mut tree.names,
            source,
            cache,
            Some(parent),
            inferred_name.as_ref(),
            false,
            flags,
        )
        .map_err(CompileTreeError::Lower)?;
        let mut header = CodeBuilder::new().finish(layout);
        let definition = source_index
            .expect("lazy compilation retains source positions")
            .locate(function.source.definition)
            .map_err(|e| CompileTreeError::Lower(LowerError::Internal(e.to_string())))?;
        header.metadata_mut().definition = definition.one_based();
        let parent = parent.clone();
        let id = runtime
            .publish_lazy_placeholder(
                header,
                Box::new(move |runtime| {
                    use crate::engine::api::core::compile::{
                        front_compile_error, lower_compile_error,
                    };
                    let mut tree = state.tree.try_borrow_mut().map_err(|_| {
                        oxide_core::vm::compile::CompileError::new(
                            oxide_core::ErrorKind::Internal,
                            "reentrant function compilation",
                        )
                    })?;
                    lower_entry(
                        runtime,
                        &mut tree,
                        &state.source,
                        Some(&state.index()),
                        TreeCache::for_resume(&state, func_id),
                        ancestor_eval,
                        Some(&parent),
                        inferred_name.clone(),
                    )
                    .map(|(result, _)| result.function)
                    .map_err(|error| match error {
                        CompileTreeError::Front(e) => {
                            front_compile_error(&e, state.source.raw_bytes(), &state.filename)
                        }
                        CompileTreeError::Lower(e) => lower_compile_error(runtime, e),
                    })
                }),
            )
            .map_err(|e| CompileTreeError::Lower(e.into()))?;
        constants.insert(id, Vec::new());
        return Ok(id);
    }

    // 1. Extract compact outline metadata & direct-child summaries (0 parent HIR blocks).
    let (
        spec,
        fast_prefix,
        mut captured_arguments,
        captured_locals,
        child_skip_pairs,
        mut direct_children,
    ) = {
        let func = tree.func(func_id);
        if func.has_with_statement {
            return Err(CompileTreeError::Lower(LowerError::Syntax(
                "with statements are not supported".into(),
            )));
        }
        if matches!(func.kind, FunctionKind::Eval(EvalKind::Direct)) {
            return Err(CompileTreeError::Lower(LowerError::unsupported(
                "direct eval code",
            )));
        }
        let outline = func.outline.as_deref().ok_or_else(|| {
            CompileTreeError::Lower(LowerError::Internal("missing FunctionOutline".into()))
        })?;
        let has_new_target =
            outline.has_new_target || func.new_target_local.is_some() || func.class_constructor;
        let spec = FrameSpec {
            param_count: func.parameters.len() as u32,
            authored_locals: func.locals.len() as u32,
            iter_vars: u32::from(func.iter_vars),
            ret_vars: u32::from(func.ret_vars),
            has_new_target,
        };
        let fast_prefix = FrameLayout::fast_prefix(spec);

        let nparams = func.parameters.len();
        let nlocals = func.locals.len();
        if outline.direct_children.is_empty() {
            // Leaf function (the common case): no recursive child calls will
            // run before `lower_single_function`, so reuse `LowerScratch`.
            let mut captured_arguments = std::mem::take(&mut cache.scratch.captured_arguments);
            captured_arguments.clear();
            captured_arguments.resize(nparams, false);
            let mut captured_locals = std::mem::take(&mut cache.scratch.captured_locals);
            captured_locals.clear();
            captured_locals.resize(nlocals, false);
            (
                spec,
                fast_prefix,
                captured_arguments,
                captured_locals,
                Vec::new(),
                Vec::new(),
            )
        } else {
            let mut captured_arguments = vec![false; nparams];
            let mut captured_locals = vec![false; nlocals];
            let mut child_skip_pairs: Vec<(FunctionId, Option<LexerCheckpoint>)> =
                Vec::with_capacity(outline.direct_children.len());
            let mut direct_children: Vec<DirectChildState> =
                Vec::with_capacity(outline.direct_children.len());

            for &child_id in &outline.direct_children {
                debug_assert!(
                    child_skip_pairs
                        .last()
                        .is_none_or(|&(prev, _)| prev < child_id),
                    "direct_children must be strictly ascending by FunctionId"
                );
                let child = tree.func(child_id);
                let child_outline = child.outline.as_deref().ok_or_else(|| {
                    CompileTreeError::Lower(LowerError::Internal(
                        "child missing FunctionOutline".into(),
                    ))
                })?;
                let is_anon = child
                    .function_name
                    .is_none_or(|name_id| tree.names.name(name_id).is_empty());
                let mut my_locals = Vec::new();
                for variable in &child.closure_variables {
                    match variable.source {
                        ClosureSource::ParentLocal(local) => {
                            let slot =
                                captured_locals.get_mut(usize::from(local)).ok_or_else(|| {
                                    CompileTreeError::Lower(LowerError::Internal(
                                        "capture local out of range".into(),
                                    ))
                                })?;
                            *slot = true;
                            my_locals.push(local);
                        }
                        ClosureSource::ParentArgument(arg) => {
                            let slot =
                                captured_arguments
                                    .get_mut(usize::from(arg))
                                    .ok_or_else(|| {
                                        CompileTreeError::Lower(LowerError::Internal(
                                            "capture arg out of range".into(),
                                        ))
                                    })?;
                            *slot = true;
                        }
                        _ => {}
                    }
                }
                child_skip_pairs.push((child_id, child_outline.resume_checkpoint));
                direct_children.push(DirectChildState {
                    id: child_id,
                    captured_locals: my_locals,
                    unit: None,
                    is_anonymous: is_anon,
                });
            }
            (
                spec,
                fast_prefix,
                captured_arguments,
                captured_locals,
                child_skip_pairs,
                direct_children,
            )
        }
    };

    // Helper: map per-constant `child_parent_locals` and `named_children`
    // from a materialized `HirFunction`, moving `captured_locals` out of
    // `direct_children` without cloning and reusing `LowerScratch` for
    // anonymous-name inference.
    // `direct_children` is strictly ascending by `FunctionId`, so binary search is O(log N).
    let build_constant_child_tables = |function: &HirFunction,
                                       direct_children: &mut [DirectChildState],
                                       need_cpl: bool,
                                       scratch: &mut LowerScratch|
     -> (Vec<Vec<u16>>, Vec<bool>) {
        if direct_children.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let nconsts = function.constants.len();
        let mut cpl: Vec<Vec<u16>> = if need_cpl {
            vec![Vec::new(); nconsts]
        } else {
            Vec::new()
        };
        scratch.child_is_anon.clear();
        scratch.child_is_anon.resize(nconsts, false);
        for (ci, constant) in function.constants.iter().enumerate() {
            if let HirConstant::Child(cid) = *constant
                && let Ok(idx) = direct_children.binary_search_by_key(&cid, |c| c.id)
            {
                if need_cpl {
                    cpl[ci] = std::mem::take(&mut direct_children[idx].captured_locals);
                }
                scratch.child_is_anon[ci] = direct_children[idx].is_anonymous;
            }
        }
        let mut named = std::mem::take(&mut scratch.named_children);
        fill_named_children(
            function,
            &scratch.child_is_anon,
            &mut scratch.inferred_name_scratch,
            &mut named,
        );
        shrink_vec_if_oversized(&mut scratch.child_is_anon, MAX_SCRATCH_CAP);
        (cpl, named)
    };

    // Pass 2 may have no resolution cache. Carry the decision through
    // both child traversal paths before consuming any outline.
    let in_module = tree.module.is_some();
    let outline = tree.func(func_id);
    let in_eval_chain =
        ancestor_eval || outline.has_direct_eval || matches!(outline.kind, FunctionKind::Eval(_));
    // Helper: materialize + resolve + verify ONLY `func_id`'s single `HirFunction`.
    let materialize_and_resolve = |tree: &mut HirTree<'_>,
                                   skip_pairs: Vec<(FunctionId, Option<LexerCheckpoint>)>|
     -> Result<Box<HirFunction>, CompileTreeError> {
        lazy_parse::materialize(tree, func_id, source, skip_pairs, &captured_locals)
    };

    // 2. Fast path (`fast_prefix.is_some()`, no children, or no child captures
    //    any `ParentLocal`): lower ALL children FIRST so peak simultaneous live
    //    full `HirFunction`s stays 1!
    let child_captures_parent_local = captured_locals.iter().any(|&c| c);
    let (function, flags_scan, precomputed, child_parent_locals, named_children) = if fast_prefix
        .is_some()
        || direct_children.is_empty()
        || !child_captures_parent_local
    {
        let my_summary = Some(fast_prefix.map_or(
            ParentCaptureSummary {
                first_local: 0,
                window_locals: 0,
            },
            FrameLayout::to_capture_summary,
        ));
        for child in &mut direct_children {
            let child_inferred = tree.functions[child.id]
                .as_mut()
                .and_then(|f| f.outline.as_deref_mut())
                .and_then(|o| o.inferred_name.clone());
            let uid = lower_streaming_node(
                runtime,
                tree,
                child.id,
                in_eval_chain,
                my_summary.as_ref(),
                child_inferred,
                source,
                source_index,
                cache,
                constants,
                None,
            )?;
            child.unit = Some(uid);
        }
        let function = materialize_and_resolve(tree, child_skip_pairs)?;
        let flags_scan = scan_func_op_flags(&function);
        if flags_scan.has_mapped_arguments {
            captured_arguments.fill(true);
        }
        let need_cpl = child_captures_parent_local || flags_scan.has_close_local;
        let (cpl, named) = build_constant_child_tables(
            &function,
            &mut direct_children,
            need_cpl,
            &mut cache.scratch,
        );
        (function, flags_scan, None, cpl, named)
    } else {
        // Rare slow path (`>= 247` params+locals or `register-stress` parent
        // with children): compute exact 3-tier layout so `ParentCaptureSummary`
        // matches `window_locals`, then lower & drop children before lowering parent.
        let function = materialize_and_resolve(tree, child_skip_pairs)?;
        let flags_scan = scan_func_op_flags(&function);
        if flags_scan.has_mapped_arguments {
            captured_arguments.fill(true);
        }
        let (cpl, named) =
            build_constant_child_tables(&function, &mut direct_children, true, &mut cache.scratch);
        let rpo = compute_reachable_rpo(&function, &mut cache.scratch);
        let mut plan = std::mem::take(&mut cache.scratch.plan);
        plan.rebuild(
            &function,
            &rpo,
            &captured_arguments,
            &captured_locals,
            &named,
            spec.has_new_target,
            false,
            &mut cache.scratch.plan_scratch,
        );
        cache.scratch.plan_scratch.recycle_after_build();
        let alloc = alloc::allocate(&function, &rpo, &plan, spec, None)
            .map_err(|e| CompileTreeError::Lower(LowerError::unsupported(e)))?;
        let my_summary = alloc.layout.to_capture_summary();
        for child in &mut direct_children {
            let child_inferred = tree.functions[child.id]
                .as_mut()
                .and_then(|f| f.outline.as_deref_mut())
                .and_then(|o| o.inferred_name.clone());
            let uid = lower_streaming_node(
                runtime,
                tree,
                child.id,
                in_eval_chain,
                Some(&my_summary),
                child_inferred,
                source,
                source_index,
                cache,
                constants,
                None,
            )?;
            child.unit = Some(uid);
        }
        (function, flags_scan, Some((rpo, plan, alloc)), cpl, named)
    };

    // Order `children` to match `function.constants`'s `HirConstant::Child` order.
    let mut children = Vec::with_capacity(direct_children.len());
    if !direct_children.is_empty() {
        for constant in &function.constants {
            if let HirConstant::Child(cid) = *constant {
                let idx = direct_children
                    .binary_search_by_key(&cid, |c| c.id)
                    .map_err(|_| {
                        CompileTreeError::Lower(LowerError::Internal(
                            "lowered child CodeUnit missing".into(),
                        ))
                    })?;
                let uid = direct_children[idx].unit.ok_or_else(|| {
                    CompileTreeError::Lower(LowerError::Internal(
                        "lowered child CodeUnit missing".into(),
                    ))
                })?;
                children.push(uid);
                if let Some(ids) = out_child_ids.as_deref_mut() {
                    ids.push(cid);
                }
            }
        }
    }
    drop(direct_children);

    // 3. Lower this single `HirFunction`, immediately DROP it and its skeleton,
    //    and publish the `CodeUnit`.
    let mut function = function;
    let is_script = parent_summary.is_none() && !matches!(function.kind, FunctionKind::Module);
    let (unit, pool) = lower_single_function(
        runtime,
        &mut function,
        &mut tree.names,
        source,
        source_index,
        cache,
        spec,
        fast_prefix,
        precomputed,
        flags_scan,
        parent_summary,
        captured_arguments,
        captured_locals,
        child_parent_locals,
        children,
        inferred_name,
        named_children,
        is_script,
        !in_module && !in_eval_chain,
    )
    .map_err(CompileTreeError::Lower)?;
    drop(function);
    #[cfg(any(test, feature = "test-support"))]
    if func_id != 0 {
        lazy_parse::diagnostics::generated(std::mem::size_of_val(&*unit.code));
    }
    if cache.lazy.is_some() {
        cache.completed.push(func_id);
    } else {
        tree.functions[func_id] = None;
    }

    let id = runtime
        .publish(unit)
        .map_err(|e| CompileTreeError::Lower(LowerError::from(e)))?;
    constants.insert(id, pool);
    Ok(id)
}

/// Lower `func_id` child-first: extract compact parent capture summary & child
/// inferred names, lower & drop every child, then take ownership of `func_id`,
/// lower it to `CodeUnit`, publish, and immediately drop `HirFunction`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn lower_tree_node(
    runtime: &mut Compiler<'_>,
    tree: &mut HirTree<'_>,
    func_id: FunctionId,
    parent_summary: Option<&ParentCaptureSummary>,
    inferred_name: Option<JsString>,
    source: &crate::source::text::SourceText,
    source_index: Option<&QuickJsSourceIndex<'_>>,
    cache: &mut TreeCache,
    constants: &mut FxHashMap<CodeUnitId, Vec<CoreValue>>,
) -> Result<CodeUnitId, LowerError> {
    // 1. Inspect this function and its direct children while both are still in `tree`.
    let (
        spec,
        fast_prefix,
        precomputed,
        my_summary,
        flags_scan,
        captured_arguments,
        captured_locals,
        child_parent_locals,
        child_jobs,
        named_children,
    ) = {
        let func = tree.func(func_id);
        if func.has_with_statement {
            return Err(LowerError::Syntax(
                "with statements are not supported".into(),
            ));
        }
        if matches!(func.kind, FunctionKind::Eval(EvalKind::Direct)) {
            return Err(LowerError::unsupported("direct eval code"));
        }
        let flags_scan = scan_func_op_flags(func);
        let spec = FrameSpec {
            param_count: func.parameters.len() as u32,
            authored_locals: func.locals.len() as u32,
            iter_vars: u32::from(func.iter_vars),
            ret_vars: u32::from(func.ret_vars),
            has_new_target: flags_scan.has_new_target,
        };
        let fast_prefix = FrameLayout::fast_prefix(spec);

        let mut captured_arguments = vec![false; func.parameters.len()];
        let mut captured_locals = vec![false; func.locals.len()];
        let has_children = func
            .constants
            .iter()
            .any(|c| matches!(c, HirConstant::Child(_)));

        let (child_parent_locals, child_jobs, named_children) = if has_children {
            let mut child_parent_locals: Vec<Vec<u16>> = vec![Vec::new(); func.constants.len()];
            let mut child_is_anonymous = vec![false; func.constants.len()];
            let mut child_list: Vec<(usize, FunctionId)> = Vec::new();

            for (ci, constant) in func.constants.iter().enumerate() {
                if let HirConstant::Child(child_id) = *constant {
                    let child = tree.func(child_id);
                    child_is_anonymous[ci] = child
                        .function_name
                        .is_none_or(|name_id| tree.names.name(name_id).is_empty());
                    for variable in &child.closure_variables {
                        match variable.source {
                            ClosureSource::ParentLocal(local) => {
                                let slot = captured_locals.get_mut(usize::from(local)).ok_or_else(
                                    || LowerError::Internal("capture local out of range".into()),
                                )?;
                                *slot = true;
                                child_parent_locals[ci].push(local);
                            }
                            ClosureSource::ParentArgument(arg) => {
                                let slot =
                                    captured_arguments.get_mut(usize::from(arg)).ok_or_else(
                                        || LowerError::Internal("capture arg out of range".into()),
                                    )?;
                                *slot = true;
                            }
                            _ => {}
                        }
                    }
                    child_list.push((ci, child_id));
                }
            }

            let inferred = inferred_child_names(func, &child_is_anonymous);
            let named_children: Vec<bool> = inferred.iter().map(Option::is_some).collect();
            let child_jobs: Vec<(FunctionId, Option<JsString>)> = child_list
                .into_iter()
                .map(|(ci, child_id)| (child_id, inferred.get(ci).copied().flatten().cloned()))
                .collect();
            (child_parent_locals, child_jobs, named_children)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        // Mapped `arguments` aliases all formal parameters via cells.
        if flags_scan.has_mapped_arguments {
            captured_arguments.fill(true);
        }

        // For fast-path functions, `window_locals == total_locals` is already final.
        // For boundary functions (`>= 247` params+locals or `register-stress`) with
        // child closures, resolve the exact 3-tier layout now so `ParentCaptureSummary`
        // matches the parent's final `window_locals`.
        let (precomputed, my_summary) = if let Some(prefix) = fast_prefix {
            (None, Some(prefix.to_capture_summary()))
        } else if !child_jobs.is_empty() {
            let rpo = func.reachable_rpo();
            let plan = LoweringPlan::build(
                func,
                &rpo,
                &captured_arguments,
                &captured_locals,
                &named_children,
                spec.has_new_target,
                false,
            );
            let alloc =
                alloc::allocate(func, &rpo, &plan, spec, None).map_err(LowerError::unsupported)?;
            let summary = alloc.layout.to_capture_summary();
            (Some((rpo, plan, alloc)), Some(summary))
        } else {
            (None, None)
        };

        (
            spec,
            fast_prefix,
            precomputed,
            my_summary,
            flags_scan,
            captured_arguments,
            captured_locals,
            child_parent_locals,
            child_jobs,
            named_children,
        )
    };

    // 2. Lower all direct children, passing ONLY the compact `ParentCaptureSummary`.
    let mut children = Vec::with_capacity(child_jobs.len());
    for (child_id, child_inferred) in child_jobs {
        children.push(lower_tree_node(
            runtime,
            tree,
            child_id,
            my_summary.as_ref(),
            child_inferred,
            source,
            source_index,
            cache,
            constants,
        )?);
    }

    // 3. Take ownership of this `HirFunction`, lower to `CodeUnit`, publish, and DROP it!
    let mut function = tree.take_func(func_id);
    let is_script = parent_summary.is_none() && !matches!(function.kind, FunctionKind::Module);
    let (unit, pool) = lower_single_function(
        runtime,
        &mut function,
        &mut tree.names,
        source,
        source_index,
        cache,
        spec,
        fast_prefix,
        precomputed,
        flags_scan,
        parent_summary,
        captured_arguments,
        captured_locals,
        child_parent_locals,
        children,
        inferred_name,
        named_children,
        is_script,
        false,
    )?;
    // Explicitly drop `function` BEFORE `publish`? Wait: `lower_single_function` already
    // consumed everything it needed from `&function`, so dropping `function` right now frees
    // the HIR before publishing!
    drop(function);

    let id = runtime.publish(unit)?;
    constants.insert(id, pool);
    Ok(id)
}

#[derive(Clone, Copy, Default)]
struct FuncOpFlags {
    has_new_target: bool,
    has_mapped_arguments: bool,
    has_arguments_or_rest: bool,
    has_pseudo_ops: bool,
    has_check_ctor: bool,
    has_close_local: bool,
}

fn scan_func_op_flags(function: &HirFunction) -> FuncOpFlags {
    let mut f = FuncOpFlags::default();
    for b in &function.blocks {
        for i in &b.ops {
            match i.op {
                HirOp::NewTarget => {
                    f.has_new_target = true;
                    f.has_pseudo_ops = true;
                }
                HirOp::CheckCtor => {
                    f.has_new_target = true;
                    f.has_check_ctor = true;
                }
                HirOp::InitDerived => {
                    f.has_new_target = true;
                    f.has_arguments_or_rest = true;
                }
                HirOp::Arguments { mapped } => {
                    f.has_arguments_or_rest = true;
                    if mapped {
                        f.has_mapped_arguments = true;
                    }
                }
                HirOp::Rest(_) => {
                    f.has_arguments_or_rest = true;
                }
                HirOp::This | HirOp::ActiveFunction | HirOp::HomeObject => {
                    f.has_pseudo_ops = true;
                }
                HirOp::CloseLocal(_) => {
                    f.has_close_local = true;
                }
                _ => {}
            }
        }
    }
    f
}

#[allow(clippy::too_many_arguments)]
fn lower_single_function(
    runtime: &mut Compiler<'_>,
    function: &mut HirFunction,
    names: &mut crate::engine::compiler::names::NameTable,
    source: &crate::source::text::SourceText,
    source_index: Option<&QuickJsSourceIndex<'_>>,
    cache: &mut TreeCache,
    spec: FrameSpec,
    fast_prefix: Option<FrameLayout>,
    precomputed: Option<(Vec<BlockId>, LoweringPlan, Allocation)>,
    flags_scan: FuncOpFlags,
    parent_summary: Option<&ParentCaptureSummary>,
    captured_arguments: Vec<bool>,
    captured_locals: Vec<bool>,
    child_parent_locals: Vec<Vec<u16>>,
    children: Vec<CodeUnitId>,
    inferred_name: Option<JsString>,
    named_children: Vec<bool>,
    is_script: bool,
    allow_sccp: bool,
) -> Result<(CodeUnit, Vec<CoreValue>), LowerError> {
    let (rpo, plan, alloc) = if let Some(pre) = precomputed {
        pre
    } else {
        let mut rpo = compute_reachable_rpo(function, &mut cache.scratch);
        // Keep the precomputed parent layout and the compatibility stack
        // check intact. Only pruning an edge invalidates the original RPO.
        if allow_sccp && rpo.len() > 1 && !function.locals.is_empty() {
            let stats = super::hir::ssa::optimize_in_order(
                function,
                &captured_locals,
                &rpo,
                Default::default(),
            );
            if stats.folded_branches != 0 {
                cache.scratch.rpo = rpo;
                rpo = compute_reachable_rpo(function, &mut cache.scratch);
            }
            #[cfg(test)]
            super::hir::verify::verify_function(function).expect("invalid HIR after SCCP");
        }
        let allow_concat = fast_prefix.is_some();
        let mut plan = std::mem::take(&mut cache.scratch.plan);
        plan.rebuild(
            function,
            &rpo,
            &captured_arguments,
            &captured_locals,
            &named_children,
            spec.has_new_target,
            allow_concat,
            &mut cache.scratch.plan_scratch,
        );
        cache.scratch.plan_scratch.recycle_after_build();
        let alloc = alloc::allocate(function, &rpo, &plan, spec, fast_prefix)
            .map_err(LowerError::unsupported)?;
        (rpo, plan, alloc)
    };
    if cache.scratch.named_children.capacity() == 0 {
        cache.scratch.named_children = recycle_vec(named_children, MAX_SCRATCH_CAP);
    }
    let deferred_cells =
        DeferredCells::plan(function, &rpo, &captured_locals, &child_parent_locals);
    let dead_closes = if flags_scan.has_close_local {
        dead_close::find(function, &rpo, &child_parent_locals)
    } else {
        FxHashSet::default()
    };
    drop(child_parent_locals);

    let mut lowerer = HirLowerer::new(
        runtime,
        function,
        names,
        source,
        source_index,
        cache,
        rpo,
        plan,
        alloc,
        captured_arguments,
        captured_locals,
        deferred_cells,
        dead_closes,
        is_script,
        inferred_name,
        !children.is_empty(),
    );
    lowerer.prologue()?;
    lowerer.emit_blocks()?;
    lowerer.finish(parent_summary, children, flags_scan)
}

const NO_SLOT: u32 = u32::MAX;
const CAPTURE_BIT: u32 = 1 << 31;

struct HirLowerer<'a, 'c> {
    runtime: &'a mut Compiler<'c>,
    function: &'a HirFunction,
    names: &'a mut crate::engine::compiler::names::NameTable,
    source: &'a crate::source::text::SourceText,
    source_index: Option<&'a QuickJsSourceIndex<'a>>,
    cache: &'a mut TreeCache,
    rpo: Vec<BlockId>,
    plan: LoweringPlan,
    alloc: Allocation,
    captured_arguments: Vec<bool>,
    captured_locals: Vec<bool>,
    deferred_cells: DeferredCells,
    dead_closes: FxHashSet<(BlockId, usize)>,
    is_script: bool,
    inferred_name: Option<JsString>,

    builder: CodeBuilder,
    /// Start PC of each `BlockId` in `builder`.
    block_pc: Vec<Option<u32>>,
    /// Forward/backward jumps to patch: `(insn_pc, target_block)`.
    fixups: Vec<(u32, BlockId)>,
    /// Target block of a block's initial compare-jump (for O(1) back-edge inversion).
    block_head_exit: Vec<BlockId>,
    /// Emitted PC -> `(source_byte_offset, active_region)`.
    origin_sites: Vec<u32>,
    origin_regions: Vec<RegionId>,
    current_site: u32,
    current_region: RegionId,

    /// Per-block intra-block TDZ check cache.
    checked: FxHashSet<u32>,
    /// `NewObjectLit` creator PC keyed by `(BlockId, new_obj_op_idx)`.
    literal_creator_pc: FxHashMap<(BlockId, usize), u32>,
    /// Constant pool values & map from HIR constant index -> pool slot.
    pool: Vec<CoreValue>,
    pool_index: Vec<u32>,
    name_keys: Vec<Option<PropertyKey>>,
    local_keys: Vec<Option<PropertyKey>>,
    child_ordinal: Vec<u32>,
    this_keys: FxHashSet<u32>,
    direct_eval_sites: Vec<u32>,

    /// Rotating scratch counter (for spilled layout or unspilled scratch regs).
    next_scratch: u32,
    /// Per-op base temp slot for unspilled rotating scratch registers.
    current_scratch_base: u32,
    /// Highest temp slot actually used (for `register_count`).
    max_temp_used: u32,
    /// Pending `ForInNext` store stubs when key_param is spilled: `(jump_pc, src_reg, dest_loc, target_block)`.
    store_stubs: Vec<(u32, u8, u32, BlockId)>,
    /// Reusable move/constant/array/position/handler scratch buffers moved out of `TreeCache::scratch`.
    moves: Vec<(u32, u32)>,
    pure_loads: Vec<(u32, PureDef)>,
    const_vals: Vec<CoreValue>,
    positions: Vec<SourcePosition>,
    region_dest: Vec<Option<(u32, u16)>>,
    region_used: Vec<bool>,
    handler_entries: Vec<(usize, Handler)>,
    handler_open: Vec<(RegionId, u32)>,
    handler_chain: Vec<RegionId>,
}

impl<'a, 'c> HirLowerer<'a, 'c> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        runtime: &'a mut Compiler<'c>,
        function: &'a HirFunction,
        names: &'a mut crate::engine::compiler::names::NameTable,
        source: &'a crate::source::text::SourceText,
        source_index: Option<&'a QuickJsSourceIndex<'a>>,
        cache: &'a mut TreeCache,
        rpo: Vec<BlockId>,
        plan: LoweringPlan,
        alloc: Allocation,
        captured_arguments: Vec<bool>,
        captured_locals: Vec<bool>,
        deferred_cells: DeferredCells,
        dead_closes: FxHashSet<(BlockId, usize)>,
        is_script: bool,
        inferred_name: Option<JsString>,
        has_children: bool,
    ) -> Self {
        let mut scratch = std::mem::take(&mut cache.scratch);
        // Keep `plan_scratch`, `rpo_*`, and child-name scratch inside `cache.scratch`
        // while moving per-lowerer buffers into `self`.
        cache.scratch.plan_scratch = scratch.plan_scratch;
        cache.scratch.rpo_seen = scratch.rpo_seen;
        cache.scratch.rpo_succ_buf = scratch.rpo_succ_buf;
        cache.scratch.rpo_stack = scratch.rpo_stack;
        cache.scratch.child_is_anon = scratch.child_is_anon;
        cache.scratch.named_children = scratch.named_children;
        cache.scratch.inferred_name_scratch = scratch.inferred_name_scratch;
        cache.scratch.captured_arguments = scratch.captured_arguments;
        cache.scratch.captured_locals = scratch.captured_locals;

        scratch.child_ordinal.clear();
        if has_children {
            scratch
                .child_ordinal
                .resize(function.constants.len(), NO_SLOT);
            let mut next_child = 0u32;
            for (ci, c) in function.constants.iter().enumerate() {
                if matches!(c, HirConstant::Child(_)) {
                    scratch.child_ordinal[ci] = next_child;
                    next_child += 1;
                }
            }
        }
        let est_insns = (plan.total_ops + rpo.len()).max(8);
        // Reserve up to `MAX_SCRATCH_CAP` for reusable emission buffers so
        // normal functions avoid growth reallocs without over-reserving on
        // huge root scripts where pure/skipped ops deflate emitted PC count.
        let origin_reserve = est_insns.min(MAX_SCRATCH_CAP);
        let max_temp_used = alloc.num_temps;
        scratch.block_pc.clear();
        scratch.block_pc.resize(function.blocks.len(), None);
        scratch.fixups.clear();
        if rpo.len() > 1 {
            scratch.fixups.reserve(rpo.len().min(MAX_SCRATCH_CAP));
        }
        scratch.block_head_exit.clear();
        scratch
            .block_head_exit
            .resize(function.blocks.len(), BlockId::NONE);
        scratch.origin_sites.clear();
        scratch.origin_sites.reserve(origin_reserve);
        scratch.origin_regions.clear();
        scratch.origin_regions.reserve(origin_reserve);
        scratch.checked.clear();
        scratch.literal_creator_pc.clear();
        // Lazily resized on first use in `pool_slot` / `name_key` / `local_key`.
        scratch.pool_index.clear();
        scratch.name_keys.clear();
        scratch.local_keys.clear();
        scratch.this_keys.clear();
        scratch.store_stubs.clear();
        scratch.moves.clear();
        scratch.pure_loads.clear();
        scratch.const_vals.clear();
        scratch.positions.clear();
        scratch.region_dest.clear();
        scratch.region_used.clear();
        scratch.handler_entries.clear();
        scratch.handler_open.clear();
        scratch.handler_chain.clear();
        Self {
            runtime,
            function,
            names,
            source,
            source_index,
            cache,
            rpo,
            plan,
            alloc,
            captured_arguments,
            captured_locals,
            deferred_cells,
            dead_closes,
            is_script,
            inferred_name,
            builder: CodeBuilder::with_capacity(est_insns),
            block_pc: scratch.block_pc,
            fixups: scratch.fixups,
            block_head_exit: scratch.block_head_exit,
            origin_sites: scratch.origin_sites,
            origin_regions: scratch.origin_regions,
            current_site: function.source.definition.get(),
            current_region: RegionId::NONE,
            checked: scratch.checked,
            literal_creator_pc: scratch.literal_creator_pc,
            pool: Vec::new(),
            pool_index: scratch.pool_index,
            name_keys: scratch.name_keys,
            local_keys: scratch.local_keys,
            child_ordinal: scratch.child_ordinal,
            this_keys: scratch.this_keys,
            direct_eval_sites: Vec::new(),
            next_scratch: 0,
            current_scratch_base: 0,
            max_temp_used,
            store_stubs: scratch.store_stubs,
            moves: scratch.moves,
            pure_loads: scratch.pure_loads,
            const_vals: scratch.const_vals,
            positions: scratch.positions,
            region_dest: scratch.region_dest,
            region_used: scratch.region_used,
            handler_entries: scratch.handler_entries,
            handler_open: scratch.handler_open,
            handler_chain: scratch.handler_chain,
        }
    }

    // ---- emission & register helpers ----

    #[inline]
    fn emit(&mut self, build: impl FnOnce(&mut CodeBuilder) -> u32) -> u32 {
        let pc = build(&mut self.builder);
        self.origin_sites.push(self.current_site);
        self.origin_regions.push(self.current_region);
        pc
    }

    #[inline]
    fn emit_jump(&mut self, build: impl FnOnce(&mut CodeBuilder) -> u32, target: BlockId) -> u32 {
        let pc = self.emit(build);
        self.fixups.push((pc, target));
        pc
    }

    #[inline]
    fn r8(reg: u32) -> Result<u8, LowerError> {
        u8::try_from(reg)
            .map_err(|_| LowerError::unsupported("functions with more than 256 registers"))
    }

    #[inline]
    fn is_wide(loc: u32) -> bool {
        loc >= SPILLED
    }

    fn spill_slot(&self, loc: u32) -> Result<(u8, i32), LowerError> {
        let (spill, _) =
            self.alloc.layout.spill.ok_or_else(|| {
                LowerError::Internal("spilled location without spill scope".into())
            })?;
        Ok((Self::r8(spill)?, (loc - SPILLED) as i32))
    }

    /// Transfer scratch register (slot 0 of scratch pool when temps spill, or rotating scratch).
    fn transfer_reg(&mut self) -> Result<u8, LowerError> {
        let layout = self.alloc.layout;
        if layout.temps_spilled() {
            Self::r8(layout.temp_base + layout.temp_registers)
        } else {
            self.rotating()
        }
    }

    /// Next turn-taking scratch register (valid for operands of one instruction).
    fn rotating(&mut self) -> Result<u8, LowerError> {
        let layout = self.alloc.layout;
        if layout.temps_spilled() {
            let idx = 1 + (self.next_scratch % (SCRATCH - 1));
            self.next_scratch = idx;
            Self::r8(layout.temp_base + layout.temp_registers + idx)
        } else {
            // Unspilled-temp layout: start from the current op's non-live scratch base.
            let base = self.current_scratch_base;
            let idx = self.next_scratch;
            self.next_scratch += 1;
            let slot = base + idx;
            self.max_temp_used = self.max_temp_used.max(slot + 1);
            Self::r8(layout.temp_base + slot)
        }
    }

    /// `count` consecutive turn-taking scratch registers.
    fn scratch_run(&mut self, count: u32) -> Result<u8, LowerError> {
        let layout = self.alloc.layout;
        if layout.temps_spilled() {
            if count >= SCRATCH {
                return Err(LowerError::Internal(
                    "scratch run exceeds SCRATCH pool".into(),
                ));
            }
            let mut start = self.next_scratch % (SCRATCH - 1);
            if start + count > SCRATCH - 1 {
                start = 0;
            }
            self.next_scratch = start + count;
            Self::r8(layout.temp_base + layout.temp_registers + 1 + start)
        } else {
            let base = self.current_scratch_base + self.next_scratch;
            self.next_scratch += count;
            self.max_temp_used = self.max_temp_used.max(base + count);
            Self::r8(layout.temp_base + base)
        }
    }

    /// Move `dst <- src` between registers and spill slots.
    fn mov(&mut self, dst: u32, src: u32) -> Result<(), LowerError> {
        if dst == src {
            return Ok(());
        }
        match (Self::is_wide(dst), Self::is_wide(src)) {
            (false, false) => {
                let (d, s) = (Self::r8(dst)?, Self::r8(src)?);
                self.emit(|b| b.ab(Opcode::Mov, d, s));
            }
            (false, true) => {
                let d = Self::r8(dst)?;
                let (spill, slot) = self.spill_slot(src)?;
                self.emit(|b| b.ab_int(Opcode::LoadSlot, d, spill, slot));
            }
            (true, false) => {
                let s = Self::r8(src)?;
                let (spill, slot) = self.spill_slot(dst)?;
                self.emit(|b| b.ab_int(Opcode::StoreSlot, s, spill, slot));
            }
            (true, true) => {
                let t = self.transfer_reg()?;
                self.mov(u32::from(t), src)?;
                self.mov(dst, u32::from(t))?;
            }
        }
        Ok(())
    }

    fn swap(&mut self, a: u32, b: u32) -> Result<(), LowerError> {
        let mut regs = [0u8; 2];
        for (reg, loc) in regs.iter_mut().zip([a, b]) {
            *reg = if Self::is_wide(loc) {
                let s = self.rotating()?;
                self.mov(u32::from(s), loc)?;
                s
            } else {
                Self::r8(loc)?
            };
        }
        let [ra, rb] = regs;
        self.emit(|builder| builder.ab(Opcode::Swap, ra, rb));
        self.mov(a, u32::from(ra))?;
        self.mov(b, u32::from(rb))
    }

    /// Parallel move `dst <- src` for distinct destinations in `self.moves`;
    /// breaks cycles with `Swap`.
    fn parallel_move_scratch(&mut self) -> Result<(), LowerError> {
        self.moves.retain(|&(dst, src)| dst != src);
        while !self.moves.is_empty() {
            let free = self
                .moves
                .iter()
                .position(|&(dst, _)| self.moves.iter().all(|&(_, src)| src != dst));
            if let Some(index) = free {
                let (dst, src) = self.moves.remove(index);
                self.mov(dst, src)?;
                continue;
            }
            let (dst, src) = self.moves.remove(0);
            self.swap(dst, src)?;
            for pending in &mut self.moves {
                if pending.1 == dst {
                    pending.1 = src;
                } else if pending.1 == src {
                    pending.1 = dst;
                }
            }
            self.moves.retain(|&(dst, src)| dst != src);
        }
        Ok(())
    }

    fn emit_pure_loads_scratch(&mut self) -> Result<(), LowerError> {
        for i in 0..self.pure_loads.len() {
            let (dst, pure) = self.pure_loads[i];
            self.load_pure_into(dst, pure)?;
        }
        self.pure_loads.clear();
        Ok(())
    }

    /// Emit `build` on a local location (`in-window` directly, or via scratch load/store).
    fn on_local(
        &mut self,
        loc: u32,
        load: bool,
        store: bool,
        build: impl FnOnce(&mut CodeBuilder, u8) -> u32,
    ) -> Result<(), LowerError> {
        if !Self::is_wide(loc) {
            let a = Self::r8(loc)?;
            self.emit(|b| build(b, a));
            return Ok(());
        }
        let scratch = self.rotating()?;
        let (spill, slot) = self.spill_slot(loc)?;
        if load {
            self.emit(|b| b.ab_int(Opcode::LoadSlot, scratch, spill, slot));
        }
        self.emit(|b| build(b, scratch));
        if store {
            self.emit(|b| b.ab_int(Opcode::StoreSlot, scratch, spill, slot));
        }
        Ok(())
    }

    /// Physical location of a `VReg` that was allocated a temp slot, or direct local/arg/this/new_target.
    fn vreg_direct_loc(&self, v: VReg) -> Option<u32> {
        if let Some(pure) = self.plan.pure_def[v.index()] {
            return match pure {
                PureDef::This => Some(0),
                PureDef::NewTarget => self.alloc.layout.new_target,
                PureDef::DirectArg(arg) => Some(1 + u32::from(arg)),
                PureDef::DirectLocal(local) => Some(self.alloc.layout.local(local)),
                _ => None,
            };
        }
        let slot = self.alloc.vreg_slot[v.index()];
        if slot != NO_LOC {
            Some(self.alloc.layout.temp(slot))
        } else {
            None
        }
    }

    /// Load a pure constant `PureDef` into `dst` (register or spill slot).
    fn load_pure_into(&mut self, dst: u32, pure: PureDef) -> Result<(), LowerError> {
        match pure {
            PureDef::This => return self.mov(dst, 0),
            PureDef::NewTarget => {
                let nt =
                    self.alloc.layout.new_target.ok_or_else(|| {
                        LowerError::Internal("new.target without register".into())
                    })?;
                return self.mov(dst, nt);
            }
            PureDef::DirectArg(arg) => return self.mov(dst, 1 + u32::from(arg)),
            PureDef::DirectLocal(local) => return self.mov(dst, self.alloc.layout.local(local)),
            _ => {}
        }
        if Self::is_wide(dst) {
            let t = self.transfer_reg()?;
            self.load_pure_into(u32::from(t), pure)?;
            return self.mov(dst, u32::from(t));
        }
        let a = Self::r8(dst)?;
        match pure {
            PureDef::Int(n) => {
                self.emit(|b| b.a_int(Opcode::LoadInt, a, n));
            }
            PureDef::Undefined => {
                self.emit(|b| b.a(Opcode::LoadUndefined, a));
            }
            PureDef::Null => {
                self.emit(|b| b.a(Opcode::LoadNull, a));
            }
            PureDef::Bool(true) => {
                self.emit(|b| b.a(Opcode::LoadTrue, a));
            }
            PureDef::Bool(false) => {
                self.emit(|b| b.a(Opcode::LoadFalse, a));
            }
            PureDef::Const(idx) => {
                let pool_slot = self.pool_slot(idx)?;
                self.emit(|b| b.a_const(Opcode::LoadConst, a, pool_slot));
            }
            PureDef::This
            | PureDef::NewTarget
            | PureDef::DirectArg(_)
            | PureDef::DirectLocal(_) => unreachable!(),
        }
        Ok(())
    }

    /// Materialize `v` into an 8-bit register for reading as an operand of the current op.
    fn read_vreg(&mut self, v: VReg) -> Result<u8, LowerError> {
        if let Some(loc) = self.vreg_direct_loc(v) {
            if !Self::is_wide(loc) {
                return Self::r8(loc);
            }
            let s = self.rotating()?;
            self.mov(u32::from(s), loc)?;
            return Ok(s);
        }
        if let Some(pure) = self.plan.pure_def[v.index()] {
            let s = self.rotating()?;
            self.load_pure_into(u32::from(s), pure)?;
            return Ok(s);
        }
        Err(LowerError::Internal(format!(
            "VReg {:?} has no assigned location or pure definition",
            v
        )))
    }

    /// Copy `v` (whether register, spill slot, or pure constant) into `dst`.
    fn copy_vreg_into(&mut self, dst: u32, v: VReg) -> Result<(), LowerError> {
        if let Some(loc) = self.vreg_direct_loc(v) {
            self.mov(dst, loc)
        } else if let Some(pure) = self.plan.pure_def[v.index()] {
            self.load_pure_into(dst, pure)
        } else {
            Err(LowerError::Internal(format!(
                "VReg {:?} has no assigned location or pure definition",
                v
            )))
        }
    }

    /// Destination register for emitting an op that produces `dst` (with optional direct-store target).
    /// Returns `(emit_reg, final_wide_loc_if_spilled)`.
    fn dest_for(
        &mut self,
        bb: BlockId,
        ii: usize,
        dst: VReg,
    ) -> Result<(u8, Option<u32>), LowerError> {
        if let Some(&target) = self.plan.direct_store_target.get(&(bb, ii)) {
            let loc = match target {
                DirectStoreTarget::Local(local) => self.alloc.layout.local(local),
                DirectStoreTarget::Arg(arg) => 1 + u32::from(arg),
            };
            if Self::is_wide(loc) {
                return Ok((self.rotating()?, Some(loc)));
            }
            return Ok((Self::r8(loc)?, None));
        }
        if !dst.is_some() || self.alloc.vreg_slot[dst.index()] == NO_LOC {
            // Unused result of a side-effecting op: write into a scratch register.
            return Ok((self.rotating()?, None));
        }
        let loc = self.alloc.layout.temp(self.alloc.vreg_slot[dst.index()]);
        if Self::is_wide(loc) {
            Ok((self.rotating()?, Some(loc)))
        } else {
            Ok((Self::r8(loc)?, None))
        }
    }

    /// Finish writing `emit_reg` to `wide_loc` if spilled, and mark TDZ checked if direct-stored.
    fn finish_dest(
        &mut self,
        bb: BlockId,
        ii: usize,
        emit_reg: u8,
        wide_loc: Option<u32>,
    ) -> Result<(), LowerError> {
        if let Some(loc) = wide_loc {
            self.mov(loc, u32::from(emit_reg))?;
        }
        if let Some(&DirectStoreTarget::Local(local)) = self.plan.direct_store_target.get(&(bb, ii))
        {
            self.checked.insert(self.alloc.layout.local(local));
        }
        Ok(())
    }

    /// Compute the call window start register for an op at `(bb, ii)`.
    /// Returns `Some(base_reg)` if `base .. base + count` fits in the unspilled window,
    /// or `None` if it must use the scratch pool / `CallSpread`.
    fn call_window_base(&mut self, bb: BlockId, ii: usize, count: u32) -> Option<u8> {
        let layout = self.alloc.layout;
        let live_top = self.alloc.op_live_top[self.alloc.block_op_base[bb.index()] + ii];
        if !layout.temps_spilled() {
            let base = layout.temp_base + live_top;
            if base + count <= oxide_core::bytecode::WINDOW {
                self.max_temp_used = self.max_temp_used.max(live_top + count);
                return Some(base as u8);
            }
        }
        None
    }

    /// Copy `operands` into consecutive registers `base .. base + operands.len()` safely.
    fn populate_consecutive(&mut self, base: u8, operands: &[VReg]) -> Result<(), LowerError> {
        self.populate_consecutive_with_prefix(base, None, operands)
    }

    /// Copy `prefix` (if any) followed by `rest` into consecutive registers safely.
    fn populate_consecutive_with_prefix(
        &mut self,
        base: u8,
        prefix: Option<VReg>,
        rest: &[VReg],
    ) -> Result<(), LowerError> {
        let base_u32 = u32::from(base);
        // Step 1: parallel-move all operands that live in registers/slots.
        self.moves.clear();
        self.pure_loads.clear();
        for (idx, v) in prefix.into_iter().chain(rest.iter().copied()).enumerate() {
            let dst = base_u32 + idx as u32;
            if let Some(src) = self.vreg_direct_loc(v) {
                self.moves.push((dst, src));
            } else if let Some(pure) = self.plan.pure_def[v.index()] {
                self.pure_loads.push((dst, pure));
            } else {
                return Err(LowerError::Internal(format!(
                    "operand VReg {:?} has no location",
                    v
                )));
            }
        }
        self.parallel_move_scratch()?;
        // Step 2: load pure constants directly into their target slots (no conflict with moves!).
        self.emit_pure_loads_scratch()
    }

    /// Whether edge moves for `args` into `target`'s block parameters are a no-op
    /// (every live param already holds its incoming arg in the same register).
    fn edge_moves_are_noop(&self, target: BlockId, args: VRegRange) -> bool {
        if args.is_empty() {
            return true;
        }
        let params = &self.function.blocks[target.index()].params;
        let arg_slice =
            &self.function.arg_pool[args.start as usize..(args.start + args.len) as usize];
        for (&param, &arg) in params.iter().zip(arg_slice.iter()) {
            let slot = self.alloc.vreg_slot[param.index()];
            if slot == NO_LOC {
                continue;
            }
            let dst = self.alloc.layout.temp(slot);
            if self.vreg_direct_loc(arg) != Some(dst) {
                return false;
            }
        }
        true
    }

    /// Emit edge moves for `args` into `target`'s block parameters.
    fn emit_edge_moves(&mut self, target: BlockId, args: VRegRange) -> Result<(), LowerError> {
        if args.is_empty() {
            return Ok(());
        }
        let params = &self.function.blocks[target.index()].params;
        let arg_slice =
            &self.function.arg_pool[args.start as usize..(args.start + args.len) as usize];
        self.moves.clear();
        self.pure_loads.clear();
        for (&param, &arg) in params.iter().zip(arg_slice.iter()) {
            let slot = self.alloc.vreg_slot[param.index()];
            if slot == NO_LOC {
                continue;
            }
            let dst = self.alloc.layout.temp(slot);
            if let Some(src) = self.vreg_direct_loc(arg) {
                self.moves.push((dst, src));
            } else if let Some(pure) = self.plan.pure_def[arg.index()] {
                self.pure_loads.push((dst, pure));
            } else {
                return Err(LowerError::Internal(format!(
                    "edge arg VReg {:?} has no location",
                    arg
                )));
            }
        }
        self.parallel_move_scratch()?;
        self.emit_pure_loads_scratch()
    }

    // ---- keys, atoms, constants ----

    fn key(&mut self, string: &JsString) -> Result<PropertyKey, LowerError> {
        if let Some(&(_, key)) = self.cache.keys.get(&string.address()) {
            return Ok(key);
        }
        let heap = self.runtime.heap_mut();
        let key = match string.flat_latin1() {
            Some(bytes) => heap.property_key_latin1(bytes)?,
            None => heap.property_key_units(&string_units(string))?,
        };
        self.cache
            .keys
            .insert(string.address(), (string.clone(), key));
        Ok(key)
    }

    fn static_key(&mut self, text: &'static str) -> Result<PropertyKey, LowerError> {
        Ok(self.runtime.heap_mut().property_key(text)?)
    }

    fn name_key(&mut self, const_idx: u32) -> Result<PropertyKey, LowerError> {
        if self.name_keys.is_empty() {
            self.name_keys.resize(self.function.constants.len(), None);
        } else if let Some(&Some(k)) = self.name_keys.get(const_idx as usize) {
            return Ok(k);
        }
        let s = match self.function.constants.get(const_idx as usize) {
            Some(HirConstant::Primitive(PrimitiveValue::String(s)))
            | Some(HirConstant::AtomString(s)) => s,
            _ => {
                return Err(LowerError::Internal(format!(
                    "constant {const_idx} is not a string"
                )));
            }
        };
        let key = self.key(s)?;
        if let Some(slot) = self.name_keys.get_mut(const_idx as usize) {
            *slot = Some(key);
        }
        Ok(key)
    }

    fn closure_key(&mut self, closure: u16) -> Result<PropertyKey, LowerError> {
        let var = self
            .function
            .closure_variables
            .get(usize::from(closure))
            .ok_or_else(|| LowerError::Internal("closure variable out of range".into()))?;
        match var.name {
            ClosureVariableName::Constant(idx) => self.name_key(idx),
            ClosureVariableName::None => self.static_key(""),
        }
    }

    fn local_key(&mut self, local: u16) -> Result<PropertyKey, LowerError> {
        if self.local_keys.is_empty() {
            self.local_keys.resize(self.function.locals.len(), None);
        } else if let Some(&Some(k)) = self.local_keys.get(usize::from(local)) {
            return Ok(k);
        }
        let info = self
            .function
            .local_info
            .get(usize::from(local))
            .copied()
            .ok_or_else(|| LowerError::Internal("local out of range".into()))?;
        let strip_lexical = self.cache.debug_info == DebugInfoMode::StripDebug
            && info.is_lexical
            && info.kind == ClosureVariableKind::Normal
            && !self.function.parameter_locals.contains(&local)
            && !matches!(self.function.kind, FunctionKind::Module);
        let key = if strip_lexical {
            self.static_key("")?
        } else if let Some(name_id) = info.name {
            let s = self
                .names
                .js_string(name_id)
                .map_err(|e| LowerError::Internal(e.to_string()))?;
            self.key(&s)?
        } else {
            self.static_key("")?
        };
        if let Some(slot) = self.local_keys.get_mut(usize::from(local)) {
            *slot = Some(key);
        }
        Ok(key)
    }

    fn atom_value(&mut self, string: &JsString) -> Result<CoreValue, LowerError> {
        self.cache.atom_value(self.runtime, string)
    }

    fn pool_slot(&mut self, idx: u32) -> Result<u32, LowerError> {
        if self.pool_index.is_empty() {
            self.pool_index
                .resize(self.function.constants.len(), NO_SLOT);
        } else if let Some(&slot) = self.pool_index.get(idx as usize)
            && slot != NO_SLOT
        {
            return Ok(slot);
        }
        let constant = self
            .function
            .constants
            .get(idx as usize)
            .ok_or_else(|| LowerError::Internal(format!("constant {idx} out of range")))?;
        let value = match constant {
            HirConstant::Primitive(PrimitiveValue::Int(n)) => CoreValue::int32(*n),
            HirConstant::Primitive(PrimitiveValue::Float(f)) => CoreValue::number(*f),
            HirConstant::AtomString(s) | HirConstant::Primitive(PrimitiveValue::String(s)) => {
                if is_tagged_int_atom(s) {
                    let heap = self.runtime.heap_mut();
                    let val = CoreValue::string(heap.alloc_string_units(&string_units(s))?);
                    heap.roots().push(val);
                    val
                } else {
                    self.atom_value(s)?
                }
            }
            HirConstant::Primitive(PrimitiveValue::BigInt(bi)) => {
                let (sign, limbs) = bi.to_bigint().to_u64_digits();
                let heap = self.runtime.heap_mut();
                let id = heap.alloc_bigint(sign == num_bigint::Sign::Minus, &limbs)?;
                let val = CoreValue::bigint(id);
                heap.roots().push(val);
                val
            }
            HirConstant::TemplateObject(site) => {
                let mut cooked_vals = Vec::with_capacity(site.cooked.len());
                for s in &site.cooked {
                    cooked_vals.push(match s {
                        Some(s) => self.atom_value(s)?,
                        None => CoreValue::UNDEFINED,
                    });
                }
                let mut raw_vals = Vec::with_capacity(site.raw.len());
                for s in &site.raw {
                    raw_vals.push(self.atom_value(s)?);
                }
                let obj = self
                    .runtime
                    .template_object(&cooked_vals, &raw_vals)
                    .map_err(LowerError::Heap)?;
                let val = CoreValue::object(obj);
                self.runtime.heap_mut().roots().push(val);
                val
            }
            HirConstant::RegExp { .. } => {
                return Err(LowerError::Internal(
                    "RegExp constant loaded via LoadConst".into(),
                ));
            }
            HirConstant::Child(_) => {
                return Err(LowerError::Internal(
                    "Child constant loaded via LoadConst".into(),
                ));
            }
        };
        let slot = self.pool.len() as u32;
        self.pool.push(value);
        self.pool_index[idx as usize] = slot;
        Ok(slot)
    }

    fn constant_core_value(&mut self, v: VReg) -> Result<Option<CoreValue>, LowerError> {
        let Some(pure) = self.plan.pure_def[v.index()] else {
            return Ok(None);
        };
        Ok(Some(match pure {
            PureDef::Int(n) => CoreValue::int32(n),
            PureDef::Undefined => CoreValue::UNDEFINED,
            PureDef::Null => CoreValue::NULL,
            PureDef::Bool(b) => CoreValue::bool(b),
            PureDef::Const(idx) => match self.function.constants.get(idx as usize) {
                Some(HirConstant::Primitive(_) | HirConstant::AtomString(_)) => {
                    let slot = self.pool_slot(idx)?;
                    let val = self.pool[slot as usize];
                    if val.as_object().is_some() {
                        return Ok(None);
                    }
                    val
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }))
    }

    fn regexp_constants(&mut self, idx: u32) -> Result<u32, LowerError> {
        let Some(HirConstant::RegExp { pattern, flags }) =
            self.function.constants.get(idx as usize)
        else {
            return Err(LowerError::Internal(format!(
                "constant {idx} is not a RegExp"
            )));
        };
        let source = self.atom_value(pattern)?;
        let flags = CoreValue::string(self.runtime.heap_mut().intern(&flags.canonical_string())?);
        let slot = self.pool.len() as u32;
        self.pool.push(source);
        self.pool.push(flags);
        Ok(slot)
    }

    fn global_flags(&self) -> u8 {
        if matches!(self.function.kind, FunctionKind::Eval(_)) {
            oxide_core::bytecode::opcode::global::EVAL
        } else {
            0
        }
    }

    // ---- TDZ check helpers ----

    fn check_init(&mut self, loc: u32, name: PropertyKey) -> Result<(), LowerError> {
        if self.checked.insert(loc) {
            self.on_local(loc, true, false, |b, a| b.a_key(Opcode::CheckInit, a, name))?;
        }
        Ok(())
    }

    fn check_cell_init(&mut self, loc: u32, name: PropertyKey) -> Result<(), LowerError> {
        if self.checked.insert(loc) {
            self.on_local(loc, true, false, |b, a| {
                b.a_key(Opcode::CheckCellInit, a, name)
            })?;
        }
        Ok(())
    }

    fn check_captured_init(&mut self, slot: u16) -> Result<(), LowerError> {
        if !self.checked.insert(CAPTURE_BIT | u32::from(slot)) {
            return Ok(());
        }
        let name = self.closure_key(slot)?;
        let a = self.rotating()?;
        self.emit(|b| b.a_capture(Opcode::LoadCaptured, a, u32::from(slot)));
        self.emit(|b| b.a_key(Opcode::CheckInit, a, name));
        Ok(())
    }

    fn cell_operand(&mut self, loc: u32) -> Result<u8, LowerError> {
        if !Self::is_wide(loc) {
            return Self::r8(loc);
        }
        let s = self.rotating()?;
        let (spill, slot) = self.spill_slot(loc)?;
        self.emit(|b| b.ab_int(Opcode::LoadSlot, s, spill, slot));
        Ok(s)
    }

    // ---- iterator record helpers ----

    /// Load 3-slot `IterVar` record into 3 consecutive registers: directly if in-window,
    /// or copied to a 3-reg scratch run if spilled.
    fn iter_window(&mut self, iter: IterVar, load: bool) -> Result<(u8, bool), LowerError> {
        let r0 = self.alloc.layout.iter_slot(iter, 0);
        let r2 = self.alloc.layout.iter_slot(iter, 2);
        if !Self::is_wide(r0) && !Self::is_wide(r2) && r2 == r0 + 2 {
            return Ok((Self::r8(r0)?, false));
        }
        let run = self.scratch_run(3)?;
        if load {
            for off in 0..3 {
                let src = self.alloc.layout.iter_slot(iter, off);
                self.mov(u32::from(run) + off, src)?;
            }
        }
        Ok((run, true))
    }

    fn store_iter_slots(
        &mut self,
        iter: IterVar,
        run: u8,
        range: std::ops::Range<u32>,
    ) -> Result<(), LowerError> {
        for off in range {
            let dst = self.alloc.layout.iter_slot(iter, off);
            self.mov(dst, u32::from(run) + off)?;
        }
        Ok(())
    }

    fn mark_iter_done_spilled(&mut self, iter: IterVar, spilled: bool) -> Result<(), LowerError> {
        if spilled {
            let done_loc = self.alloc.layout.iter_slot(iter, 2);
            self.load_pure_into(done_loc, PureDef::Bool(true))?;
        }
        Ok(())
    }

    // ---- prologue ----

    fn prologue(&mut self) -> Result<(), LowerError> {
        self.current_region = RegionId::NONE;
        self.current_site = self.function.source.definition.get();

        if self.function.execution_kind == ExecutionKind::Async {
            self.emit(|b| b.op(Opcode::AsyncStart));
        }
        if let Some((spill, slots)) = self.alloc.layout.spill {
            let spill = Self::r8(spill)?;
            self.emit(|b| b.a_count(Opcode::NewSpill, spill, slots));
        }
        if self.is_script {
            use oxide_core::bytecode::opcode::global;
            let mut declarations = Vec::new();
            let eval = self.global_flags();
            for index in 0..self.function.closure_variables.len() {
                let variable = self.function.closure_variables[index];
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
                    self.emit(|b| b.raw(Insn::new(check, 0, flags, 0, key.raw())));
                }
            }
            for (declare, flags, key) in declarations {
                self.emit(|b| b.raw(Insn::new(declare, 0, flags, 0, key.raw())));
            }
        }
        self.current_scratch_base = 0;
        if let Some(local) = self.function.function_name_local {
            self.next_scratch = 0;
            let loc = self.alloc.layout.local(local);
            self.on_local(loc, false, true, |b, a| b.a(Opcode::LoadFunction, a))?;
        }
        for arg in 0..self.captured_arguments.len() {
            if self.captured_arguments[arg] {
                let reg = Self::r8(1 + arg as u32)?;
                self.emit(|b| b.ab(Opcode::NewCell, reg, reg));
            }
        }
        for local in 0..self.captured_locals.len() {
            self.next_scratch = 0;
            let loc = self.alloc.layout.local(local as u16);
            let lexical = self.function.local_info[local].is_lexical;
            match (self.captured_locals[local], lexical) {
                (true, true) if self.deferred_cells.contains(local as u16) => continue,
                (true, true) => {
                    self.on_local(loc, false, true, |b, a| b.a(Opcode::NewCellEmpty, a))?
                }
                (true, false) => {
                    self.on_local(loc, true, true, |b, a| b.ab(Opcode::NewCell, a, a))?
                }
                (false, true) => {
                    self.on_local(loc, false, true, |b, a| b.a(Opcode::LoadEmpty, a))?
                }
                (false, false) => continue,
            }
        }
        Ok(())
    }

    // ---- basic-block emission ----

    fn emit_blocks(&mut self) -> Result<(), LowerError> {
        let rpo_len = self.rpo.len();
        for pos in 0..rpo_len {
            let bb = self.rpo[pos];
            let next_bb = self.rpo.get(pos + 1).copied();
            self.block_pc[bb.index()] = Some(self.builder.pc());
            self.current_region = self.function.blocks[bb.index()].region;
            self.checked.clear();

            let nops = self.function.blocks[bb.index()].ops.len();
            let op_base = self.alloc.block_op_base[bb.index()];
            for ii in 0..nops {
                self.next_scratch = 0;
                self.current_scratch_base = self.alloc.op_scratch_base[op_base + ii];
                let insn = self.function.blocks[bb.index()].ops[ii];
                if insn.site != HirInsn::NO_SITE {
                    self.current_site = insn.site;
                }
                if self.plan.is_skipped(bb, ii) {
                    continue;
                }
                self.emit_op(bb, ii, insn)?;
            }

            self.next_scratch = 0;
            self.current_scratch_base = self.alloc.num_temps;
            let term_site = self.function.blocks[bb.index()].term_site;
            if term_site != HirInsn::NO_SITE {
                self.current_site = term_site;
            }
            let term = self.function.blocks[bb.index()].term;
            self.emit_terminator(bb, term, next_bb)?;
        }
        Ok(())
    }

    fn emit_op(&mut self, bb: BlockId, ii: usize, insn: HirInsn) -> Result<(), LowerError> {
        // Pure/deferred ops need no emission unless they have side effects
        // or were direct-retargeted into a local/arg (e.g. multi-use `a[++k]`).
        if insn.dst.is_some()
            && self.plan.pure_def[insn.dst.index()].is_some()
            && (self.plan.direct_store_target.is_empty()
                || !self.plan.direct_store_target.contains_key(&(bb, ii)))
            && !matches!(insn.op, HirOp::GetLocal { check: true, .. })
        {
            return Ok(());
        }
        // Unused pure ops (`use_count == 0`, no effects).
        if insn.dst.is_some()
            && self.plan.use_count[insn.dst.index()] == 0
            && insn.op.effects().is_pure()
            && (self.plan.direct_store_target.is_empty()
                || !self.plan.direct_store_target.contains_key(&(bb, ii)))
        {
            return Ok(());
        }

        // ConcatN chain root?
        if !self.plan.concat_chains.is_empty()
            && let Some(chain) = self.plan.concat_chains.get(&(bb, ii))
        {
            let mut buf = [VReg::NONE; opt::CONCAT_OPERANDS];
            let len = chain.len();
            buf[..len].copy_from_slice(chain);
            return self.emit_concat_n(bb, ii, insn.dst, &buf[..len]);
        }

        match insn.op {
            HirOp::Nop | HirOp::ParameterInitializationEnd => {}
            HirOp::ConstInt(_)
            | HirOp::Const(_)
            | HirOp::Undefined
            | HirOp::Null
            | HirOp::True
            | HirOp::False
            | HirOp::This
            | HirOp::NewTarget => {
                // Only reached if not marked PureDef (e.g., NewTarget when unused).
            }
            HirOp::Copy(src) => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.copy_vreg_into(u32::from(d), src)?;
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::ActiveFunction => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a(Opcode::LoadFunction, d));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::HomeObject => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a(Opcode::LoadHomeObject, d));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::Arguments { mapped } => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_int(Opcode::NewArguments, d, i32::from(mapped)));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::Rest(start) => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_int(Opcode::Rest, d, i32::from(start)));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::NewRegExp(idx) => {
                let slot = self.regexp_constants(idx)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_const(Opcode::NewRegExp, d, slot));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::MakeClosure(idx) => {
                let ord = self
                    .child_ordinal
                    .get(idx as usize)
                    .copied()
                    .filter(|&o| o != NO_SLOT)
                    .ok_or_else(|| LowerError::Internal("MakeClosure of non-child".into()))?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_child(Opcode::MakeClosure, d, ord));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::NewObject(slots) => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                if let Some(&lit) = self.plan.plain_literals.get(&(bb, ii)) {
                    let at = self
                        .emit(|b| b.a_count(Opcode::NewObjectLit, d, u32::from(lit.field_count)));
                    self.literal_creator_pc.insert((bb, ii), at);
                } else {
                    let hint = self
                        .plan
                        .object_slot_hints
                        .get(&(bb, ii))
                        .copied()
                        .unwrap_or(slots);
                    self.emit(|b| b.a_count(Opcode::NewObject, d, hint));
                }
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::NewArray(range) => {
                self.emit_new_array(bb, ii, insn.dst, range)?;
            }

            // ---- operators ----
            HirOp::Unary { op, src } => {
                let actual_src = self
                    .plan
                    .inc_dec_bypass
                    .get(&(bb, ii))
                    .copied()
                    .unwrap_or(src);
                let s = self.read_vreg(actual_src)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                let core_op = match op {
                    UnaryOp::Neg => Opcode::Neg,
                    UnaryOp::Plus => Opcode::Plus,
                    UnaryOp::ToNumeric => Opcode::ToNumeric,
                    UnaryOp::Inc => {
                        if self.plan.inc_get_elem_sites.contains(&(bb, ii)) {
                            Opcode::IncGetElem
                        } else {
                            Opcode::Inc
                        }
                    }
                    UnaryOp::Dec => Opcode::Dec,
                    UnaryOp::BitNot => Opcode::BitNot,
                    UnaryOp::Not => Opcode::Not,
                    UnaryOp::TypeOf => Opcode::TypeOf,
                    UnaryOp::ToPropKey => Opcode::ToPropertyKey,
                    UnaryOp::ToObject => Opcode::ToObject,
                    UnaryOp::IsUndefinedOrNull => Opcode::IsUndefinedOrNull,
                };
                self.emit(|b| b.ab(core_op, d, s));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::Binary { op, lhs, rhs } => {
                let (core_op, imm_op) = match op {
                    BinaryOp::Add => (Opcode::Add, Some(Opcode::AddI)),
                    BinaryOp::Sub => (Opcode::Sub, Some(Opcode::SubI)),
                    BinaryOp::Mul => (Opcode::Mul, Some(Opcode::MulI)),
                    BinaryOp::Div => (Opcode::Div, None),
                    BinaryOp::Mod => (Opcode::Mod, None),
                    BinaryOp::Pow => (Opcode::Pow, None),
                    BinaryOp::Shl => (Opcode::Shl, Some(Opcode::ShlI)),
                    BinaryOp::Sar => (Opcode::Sar, Some(Opcode::SarI)),
                    BinaryOp::Shr => (Opcode::Shr, Some(Opcode::ShrI)),
                    BinaryOp::BitAnd => (Opcode::BitAnd, Some(Opcode::BitAndI)),
                    BinaryOp::BitOr => (Opcode::BitOr, Some(Opcode::BitOrI)),
                    BinaryOp::BitXor => (Opcode::BitXor, Some(Opcode::BitXorI)),
                    BinaryOp::InstanceOf => (Opcode::InstanceOf, None),
                    BinaryOp::In => (Opcode::In, None),
                };
                if let (Some(imm_op), Some(PureDef::Int(n))) =
                    (imm_op, self.plan.pure_def[rhs.index()])
                {
                    let l = self.read_vreg(lhs)?;
                    let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                    self.emit(|b| b.ab_int(imm_op, d, l, n));
                    self.finish_dest(bb, ii, d, wide)?;
                } else {
                    let l = self.read_vreg(lhs)?;
                    let r = self.read_vreg(rhs)?;
                    let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                    self.emit(|b| b.abc(core_op, d, l, r));
                    self.finish_dest(bb, ii, d, wide)?;
                }
            }
            HirOp::Compare { op, lhs, rhs } => {
                let l = self.read_vreg(lhs)?;
                let r = self.read_vreg(rhs)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.abc(cmp_value_op(op), d, l, r));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::ToPropertyKeyOf { obj, raw } => {
                let o = self.read_vreg(obj)?;
                let r = self.read_vreg(raw)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.abc(Opcode::ToPropertyKeyOf, d, r, o));
                self.finish_dest(bb, ii, d, wide)?;
            }

            // ---- locals, args, captures, globals ----
            HirOp::GetLocal { local, check } => {
                let loc = self.alloc.layout.local(local);
                let captured = self.captured_locals[usize::from(local)];
                if check {
                    let key = self.local_key(local)?;
                    if captured {
                        self.check_cell_init(loc, key)?;
                    } else {
                        self.check_init(loc, key)?;
                    }
                }
                if insn.dst.is_some()
                    && (self.alloc.vreg_slot[insn.dst.index()] != NO_LOC
                        || self.plan.direct_store_target.contains_key(&(bb, ii)))
                {
                    let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                    if captured {
                        let cell = self.cell_operand(loc)?;
                        self.emit(|b| b.ab(Opcode::LoadCell, d, cell));
                    } else {
                        self.mov(u32::from(d), loc)?;
                    }
                    self.finish_dest(bb, ii, d, wide)?;
                }
            }
            HirOp::InitLocal { local, val } if self.deferred_cells.contains(local) => {
                let loc = self.alloc.layout.local(local);
                let v = self.read_vreg(val)?;
                self.on_local(loc, false, true, |b, a| b.ab(Opcode::NewCell, a, v))?;
            }
            HirOp::PutLocal { local, val, check } => {
                let loc = self.alloc.layout.local(local);
                let captured = self.captured_locals[usize::from(local)];
                if check {
                    let key = self.local_key(local)?;
                    if captured {
                        self.check_cell_init(loc, key)?;
                    } else {
                        self.check_init(loc, key)?;
                    }
                }
                if captured {
                    let v = self.read_vreg(val)?;
                    let cell = self.cell_operand(loc)?;
                    self.emit(|b| b.ab(Opcode::StoreCell, cell, v));
                } else {
                    self.copy_vreg_into(loc, val)?;
                    self.checked.insert(loc);
                }
            }
            HirOp::InitLocal { local, val } => {
                let loc = self.alloc.layout.local(local);
                if self.captured_locals[usize::from(local)] {
                    let v = self.read_vreg(val)?;
                    let cell = self.cell_operand(loc)?;
                    self.emit(|b| b.ab(Opcode::StoreCell, cell, v));
                } else {
                    self.copy_vreg_into(loc, val)?;
                    self.checked.insert(loc);
                }
            }
            HirOp::InitDerivedLocal { local, val } => {
                let loc = self.alloc.layout.local(local);
                let v = self.read_vreg(val)?;
                if self.captured_locals[usize::from(local)] {
                    let cell = self.cell_operand(loc)?;
                    self.emit(|b| b.ab(Opcode::InitThisCell, cell, v));
                } else {
                    self.on_local(loc, true, true, |b, a| b.ab(Opcode::InitThis, a, v))?;
                }
            }
            HirOp::ClearLocal(local) if self.deferred_cells.contains(local) => {}
            HirOp::ClearLocal(local) => {
                let loc = self.alloc.layout.local(local);
                self.checked.remove(&loc);
                if self.captured_locals[usize::from(local)] {
                    self.on_local(loc, true, false, |b, a| b.a(Opcode::ClearCell, a))?;
                } else {
                    self.on_local(loc, false, true, |b, a| b.a(Opcode::LoadEmpty, a))?;
                }
            }
            HirOp::CloseLocal(local) => {
                if self.captured_locals[usize::from(local)] {
                    let loc = self.alloc.layout.local(local);
                    if self.dead_closes.contains(&(bb, ii)) {
                        self.on_local(loc, false, true, |b, a| b.a(Opcode::LoadUndefined, a))?;
                    } else {
                        self.on_local(loc, true, true, |b, a| b.a(Opcode::CloseCell, a))?;
                    }
                }
            }
            HirOp::GetArg(arg) => {
                let loc = 1 + u32::from(arg);
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                if self.captured_arguments[usize::from(arg)] {
                    let cell = Self::r8(loc)?;
                    self.emit(|b| b.ab(Opcode::LoadCell, d, cell));
                } else {
                    self.mov(u32::from(d), loc)?;
                }
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutArg { arg, val } => {
                let loc = 1 + u32::from(arg);
                if self.captured_arguments[usize::from(arg)] {
                    let v = self.read_vreg(val)?;
                    let cell = Self::r8(loc)?;
                    self.emit(|b| b.ab(Opcode::StoreCell, cell, v));
                } else {
                    self.copy_vreg_into(loc, val)?;
                }
            }
            HirOp::GetCapture { slot, check } => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_capture(Opcode::LoadCaptured, d, u32::from(slot)));
                if check && self.checked.insert(CAPTURE_BIT | u32::from(slot)) {
                    let key = self.closure_key(slot)?;
                    self.emit(|b| b.a_key(Opcode::CheckInit, d, key));
                }
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutCapture { slot, val, check } => {
                if check {
                    self.check_captured_init(slot)?;
                }
                let v = self.read_vreg(val)?;
                self.emit(|b| b.a_capture(Opcode::StoreCaptured, v, u32::from(slot)));
            }
            HirOp::InitCapture { slot, val } => {
                let v = self.read_vreg(val)?;
                self.emit(|b| b.a_capture(Opcode::StoreCaptured, v, u32::from(slot)));
            }
            HirOp::InitDerivedCapture { slot, val } => {
                let v = self.read_vreg(val)?;
                self.emit(|b| b.a_capture(Opcode::InitThisCaptured, v, u32::from(slot)));
            }
            HirOp::GetGlobal { slot, or_undef } => {
                let key = self.closure_key(slot)?;
                let op = if or_undef {
                    Opcode::GetGlobalOrUndefined
                } else {
                    Opcode::GetGlobal
                };
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_key(op, d, key));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutGlobal { slot, val, define } => {
                let key = self.closure_key(slot)?;
                let v = self.read_vreg(val)?;
                if define {
                    let flags = self.global_flags();
                    self.emit(|b| b.raw(Insn::new(Opcode::DefineGlobal, v, flags, 0, key.raw())));
                } else {
                    self.emit(|b| b.a_key(Opcode::SetGlobal, v, key));
                }
            }
            HirOp::DeleteGlobal(slot) => {
                let key = self.closure_key(slot)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_key(Opcode::DeleteGlobal, d, key));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::GlobalRef(slot) => {
                let key = self.closure_key(slot)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.a_key(Opcode::GlobalRef, d, key));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::GetRef {
                env,
                name,
                or_undef,
            } => {
                let key = self.name_key(name)?;
                let e = self.read_vreg(env)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| {
                    b.raw(Insn::new(
                        Opcode::GetRef,
                        d,
                        e,
                        u8::from(or_undef),
                        key.raw(),
                    ))
                });
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutRef { env, name, val } => {
                let key = self.name_key(name)?;
                let e = self.read_vreg(env)?;
                let v = self.read_vreg(val)?;
                self.emit(|b| b.ab_key(Opcode::PutRef, e, v, key));
            }
            HirOp::ThrowConstAssign(name) | HirOp::ThrowRedeclaration(name) => {
                let key = self.name_key(name)?;
                self.emit(|b| b.key(Opcode::ThrowConstAssign, key));
            }

            // ---- properties & literals ----
            HirOp::GetField { obj, name } => {
                let key = self.name_key(name)?;
                let o = self.read_vreg(obj)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.ab_key(Opcode::GetField, d, o, key));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutField { obj, name, val } => {
                let key = self.name_key(name)?;
                let o = self.read_vreg(obj)?;
                let v = self.read_vreg(val)?;
                if o == 0 {
                    self.this_keys.insert(key.raw());
                }
                self.emit(|b| b.ab_key(Opcode::SetField, o, v, key));
            }
            HirOp::DefineField { obj, name, val } => {
                let key = self.name_key(name)?;
                let o = self.read_vreg(obj)?;
                let v = self.read_vreg(val)?;
                if let Some(&slot) = self.plan.literal_field_slots.get(&(bb, ii)) {
                    self.emit(|b| b.raw(Insn::new(Opcode::InitField, o, v, slot, key.raw())));
                    if let Some(&creator_op) = self.plan.literal_finishes.get(&(bb, ii)) {
                        let creator_pc = self.literal_creator_pc[&(bb, creator_op)];
                        self.emit(|b| b.a_int(Opcode::FinishObjectLit, o, creator_pc as i32));
                    }
                } else {
                    self.emit(|b| b.ab_key(Opcode::DefineField, o, v, key));
                }
            }
            HirOp::DeleteField { obj, name } => {
                let key = self.name_key(name)?;
                let o = self.read_vreg(obj)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.ab_key(Opcode::DeleteField, d, o, key));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::GetElem { obj, key } => {
                let o = self.read_vreg(obj)?;
                let k = self.read_vreg(key)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.abc(Opcode::GetElem, d, o, k));
                if self.plan.inc_get_elem_sites.contains(&(bb, ii)) {
                    self.builder.hint_increment_element();
                }
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutElem { obj, key, val } => {
                let o = self.read_vreg(obj)?;
                let k = self.read_vreg(key)?;
                let v = self.read_vreg(val)?;
                self.emit(|b| b.abc(Opcode::SetElem, o, k, v));
            }
            HirOp::DefineElem { obj, key, val } => {
                let o = self.read_vreg(obj)?;
                let k = self.read_vreg(key)?;
                let v = self.read_vreg(val)?;
                self.emit(|b| b.abc(Opcode::DefineElem, o, k, v));
            }
            HirOp::DeleteElem { obj, key } => {
                let o = self.read_vreg(obj)?;
                let k = self.read_vreg(key)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.abc(Opcode::DeleteElem, d, o, k));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::SetProto { obj, proto } => {
                let o = self.read_vreg(obj)?;
                let p = self.read_vreg(proto)?;
                self.emit(|b| b.ab(Opcode::SetProto, o, p));
            }
            HirOp::CopyData { dst, src } => {
                let d = self.read_vreg(dst)?;
                let s = self.read_vreg(src)?;
                self.emit(|b| b.ab(Opcode::CopyData, d, s));
            }
            HirOp::CopyDataExcluded { dst, src, excluded } => {
                let d = self.read_vreg(dst)?;
                let s = self.read_vreg(src)?;
                let e = self.read_vreg(excluded)?;
                self.emit(|b| b.abc(Opcode::CopyDataExcluded, d, s, e));
            }
            HirOp::DefineMethod(idx) => {
                let m = self.function.cold.method_defs[idx as usize];
                let key = self.name_key(m.key)?;
                let o = self.read_vreg(m.obj)?;
                let f = self.read_vreg(m.func)?;
                let flags = method_flags(m.kind, m.enumerable);
                self.emit(|b| {
                    b.raw(Insn::new(
                        Opcode::DefineMethod,
                        o,
                        f,
                        flags as u8,
                        key.raw(),
                    ))
                });
            }
            HirOp::DefineMethodComputed(idx) => {
                let m = self.function.cold.method_defs_computed[idx as usize];
                let o = self.read_vreg(m.obj)?;
                let k = self.read_vreg(m.key)?;
                let f = self.read_vreg(m.func)?;
                let flags = method_flags(m.kind, m.enumerable);
                self.emit(|b| b.raw(Insn::new(Opcode::DefineMethodComputed, o, k, f, flags)));
            }
            HirOp::SetName { func, name } => {
                let f = self.read_vreg(func)?;
                let slot = self.pool_slot(name)?;
                let s = self.rotating()?;
                self.emit(|b| b.a_const(Opcode::LoadConst, s, slot));
                self.emit(|b| b.ab(Opcode::SetFunctionName, f, s));
            }
            HirOp::SetNameComputed { func, key } => {
                let f = self.read_vreg(func)?;
                let k = self.read_vreg(key)?;
                self.emit(|b| b.ab(Opcode::SetFunctionName, f, k));
            }

            // ---- calls & spread ----
            HirOp::Call { callee, args } => {
                let arg_slice =
                    &self.function.arg_pool[args.start as usize..(args.start + args.len) as usize];
                self.emit_call(
                    bb,
                    ii,
                    insn.dst,
                    Opcode::Call,
                    Some(callee),
                    arg_slice,
                    1,
                    false,
                )?;
            }
            HirOp::EvalCall { callee, args } => {
                let arg_slice =
                    &self.function.arg_pool[args.start as usize..(args.start + args.len) as usize];
                self.emit_call(
                    bb,
                    ii,
                    insn.dst,
                    Opcode::Call,
                    Some(callee),
                    arg_slice,
                    1,
                    true,
                )?;
            }
            HirOp::CallMethod { recv, args } => {
                let arg_slice =
                    &self.function.arg_pool[args.start as usize..(args.start + args.len) as usize];
                self.emit_call(
                    bb,
                    ii,
                    insn.dst,
                    Opcode::CallMethod,
                    Some(recv),
                    arg_slice,
                    2,
                    false,
                )?;
            }
            HirOp::Construct { callee, args } => {
                let arg_slice =
                    &self.function.arg_pool[args.start as usize..(args.start + args.len) as usize];
                self.emit_call(
                    bb,
                    ii,
                    insn.dst,
                    Opcode::New,
                    Some(callee),
                    arg_slice,
                    2,
                    false,
                )?;
            }
            HirOp::TemplateCall { args, method } => {
                let slice =
                    &self.function.arg_pool[args.start as usize..(args.start + args.len) as usize];
                let (op, fixed) = if method {
                    (Opcode::CallMethod, 2)
                } else {
                    (Opcode::Call, 1)
                };
                self.emit_call(bb, ii, insn.dst, op, None, slice, fixed, false)?;
            }
            HirOp::CallSpread {
                callee,
                recv,
                args_arr,
            } => {
                self.emit_spread_call(
                    bb,
                    ii,
                    insn.dst,
                    Opcode::CallSpread,
                    callee,
                    Some(recv),
                    args_arr,
                    false,
                )?;
            }
            HirOp::EvalCallSpread { callee, args_arr } => {
                self.emit_spread_call(
                    bb,
                    ii,
                    insn.dst,
                    Opcode::CallSpread,
                    callee,
                    None,
                    args_arr,
                    true,
                )?;
            }
            HirOp::ConstructSpread {
                callee,
                new_target,
                args_arr,
            } => {
                self.emit_spread_call(
                    bb,
                    ii,
                    insn.dst,
                    Opcode::NewSpread,
                    callee,
                    Some(new_target),
                    args_arr,
                    false,
                )?;
            }
            HirOp::AppendSpread { arr, idx, src } => {
                // `AppendSpread(array, index, source)` modifies `index` in place!
                let a = self.read_vreg(arr)?;
                let s = self.read_vreg(src)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                let cur_idx_loc = self.vreg_direct_loc(idx);
                if cur_idx_loc == Some(u32::from(d)) && d != a && d != s {
                    self.emit(|b| b.abc(Opcode::AppendSpread, a, d, s));
                    self.finish_dest(bb, ii, d, wide)?;
                } else if d != a && d != s {
                    self.copy_vreg_into(u32::from(d), idx)?;
                    self.emit(|b| b.abc(Opcode::AppendSpread, a, d, s));
                    self.finish_dest(bb, ii, d, wide)?;
                } else {
                    let mut idx_r = self.rotating()?;
                    while idx_r == a || idx_r == s {
                        idx_r = self.rotating()?;
                    }
                    self.copy_vreg_into(u32::from(idx_r), idx)?;
                    self.emit(|b| b.abc(Opcode::AppendSpread, a, idx_r, s));
                    self.mov(u32::from(d), u32::from(idx_r))?;
                    self.finish_dest(bb, ii, d, wide)?;
                }
            }
            HirOp::ImportCall { spec, opts } => {
                let s = self.read_vreg(spec)?;
                let o = self.read_vreg(opts)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.abc(Opcode::ImportCall, d, s, o));
                self.finish_dest(bb, ii, d, wide)?;
            }

            // ---- iteration ----
            HirOp::ForInStart(src) => {
                let s = self.read_vreg(src)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.ab(Opcode::ForInStart, d, s));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::IterStart {
                iter,
                iterable,
                generic,
            } => {
                let src = self.read_vreg(iterable)?;
                let (rec, spilled) = self.iter_window(iter, false)?;
                self.emit(|b| b.ab_int(Opcode::IterStart, rec, src, i32::from(generic)));
                if spilled {
                    self.store_iter_slots(iter, rec, 0..3)?;
                }
            }
            HirOp::IterStartAsync { iter, iterable } => {
                let src = self.read_vreg(iterable)?;
                let (rec, spilled) = self.iter_window(iter, false)?;
                self.emit(|b| b.ab(Opcode::IterStartAsync, rec, src));
                if spilled {
                    self.store_iter_slots(iter, rec, 0..3)?;
                }
            }
            HirOp::IterNext { iter, done_dst } => {
                let (rec, spilled) = self.iter_window(iter, true)?;
                let (val_r, val_wide) = self.dest_for(bb, ii, insn.dst)?;
                let (done_r, done_wide) = self.dest_for(bb, ii, done_dst)?;
                // Ensure val_r and done_r don't collide if both are dead scratch regs.
                let done_r = if done_r == val_r {
                    self.rotating()?
                } else {
                    done_r
                };
                self.mark_iter_done_spilled(iter, spilled)?;
                self.emit(|b| b.abc(Opcode::IterNext, val_r, rec, done_r));
                if spilled {
                    self.store_iter_slots(iter, rec, 2..3)?;
                }
                if let Some(w) = val_wide {
                    self.mov(w, u32::from(val_r))?;
                }
                if let Some(w) = done_wide {
                    self.mov(w, u32::from(done_r))?;
                }
            }
            HirOp::IterNextRaw { iter } => {
                let (rec, spilled) = self.iter_window(iter, true)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.mark_iter_done_spilled(iter, spilled)?;
                self.emit(|b| b.ab(Opcode::IterNextRaw, d, rec));
                if spilled {
                    self.store_iter_slots(iter, rec, 2..3)?;
                }
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::IterResult {
                iter,
                settled,
                done_dst,
            } => {
                // `IterResult(result, record, done)` overwrites `result` in place with the value!
                let (rec, spilled) = self.iter_window(iter, true)?;
                let (val_r, val_wide) = self.dest_for(bb, ii, insn.dst)?;
                if self.vreg_direct_loc(settled) != Some(u32::from(val_r)) {
                    self.copy_vreg_into(u32::from(val_r), settled)?;
                }
                let (done_r, done_wide) = self.dest_for(bb, ii, done_dst)?;
                let done_r = if done_r == val_r {
                    self.rotating()?
                } else {
                    done_r
                };
                self.mark_iter_done_spilled(iter, spilled)?;
                self.emit(|b| b.abc(Opcode::IterResult, val_r, rec, done_r));
                if spilled {
                    self.store_iter_slots(iter, rec, 2..3)?;
                }
                if let Some(w) = val_wide {
                    self.mov(w, u32::from(val_r))?;
                }
                if let Some(w) = done_wide {
                    self.mov(w, u32::from(done_r))?;
                }
            }
            HirOp::IterClose(iter) => {
                let (rec, spilled) = self.iter_window(iter, true)?;
                self.mark_iter_done_spilled(iter, spilled)?;
                self.emit(|b| b.a(Opcode::IterClose, rec));
            }
            HirOp::IterObject(iter) => {
                let src = self.alloc.layout.iter_slot(iter, 0);
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.mov(u32::from(d), src)?;
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::IterCallNext { iter, arg } => {
                let (rec, spilled) = self.iter_window(iter, true)?;
                let a = self.read_vreg(arg)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.abc(Opcode::IterCallNext, d, rec, a));
                if spilled {
                    self.store_iter_slots(iter, rec, 2..3)?;
                }
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::IterCallReturn {
                iter,
                arg,
                missing_dst,
            } => {
                self.emit_iter_call(bb, ii, insn.dst, missing_dst, iter, arg, 0)?;
            }
            HirOp::IterCallThrow {
                iter,
                arg,
                missing_dst,
            } => {
                self.emit_iter_call(bb, ii, insn.dst, missing_dst, iter, arg, 1)?;
            }
            HirOp::IterCallReturnNoArg {
                iter,
                arg,
                missing_dst,
            } => {
                self.emit_iter_call(bb, ii, insn.dst, missing_dst, iter, arg, 2)?;
            }
            HirOp::IterCheckObject(val) => {
                let v = self.read_vreg(val)?;
                self.emit(|b| b.a(Opcode::IterCheckObject, v));
            }

            // ---- suspension ----
            HirOp::InitialYield => {
                self.emit(|b| b.op(Opcode::InitialYield));
            }
            HirOp::Yield { val, kind_dst } => {
                self.emit_yield(bb, ii, Opcode::Yield, insn.dst, kind_dst, val)?;
            }
            HirOp::YieldStar { val, kind_dst } => {
                self.emit_yield(bb, ii, Opcode::YieldStar, insn.dst, kind_dst, val)?;
            }
            HirOp::Await(val) => {
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                if self.vreg_direct_loc(val) != Some(u32::from(d)) {
                    self.copy_vreg_into(u32::from(d), val)?;
                }
                self.emit(|b| b.a(Opcode::Await, d));
                self.finish_dest(bb, ii, d, wide)?;
            }

            // ---- classes, super & private ----
            HirOp::CheckCtor => {
                let nt =
                    self.alloc.layout.new_target.ok_or_else(|| {
                        LowerError::Internal("CheckCtor without new.target".into())
                    })?;
                let r = Self::r8(nt)?;
                self.emit(|b| b.a(Opcode::CheckCtor, r));
            }
            HirOp::InitDerived => {
                let nt =
                    self.alloc.layout.new_target.ok_or_else(|| {
                        LowerError::Internal("InitDerived without new.target".into())
                    })?;
                let nt_r = Self::r8(nt)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.ab(Opcode::InitDerived, d, nt_r));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::MakeClass(idx) => {
                let c = self.function.cold.class_defs[idx as usize];
                let key = self.name_key(c.name)?;
                // `MakeClass(a, b, has_heritage, key)` overwrites `a` with ctor and `b` with proto!
                let (ra, rb) = if let Some(base) = self.call_window_base(bb, ii, 2) {
                    (base, base + 1)
                } else {
                    let run = self.scratch_run(2)?;
                    (run, run + 1)
                };
                self.populate_consecutive(ra, &[c.parent, c.closure])?;
                self.emit(|b| {
                    b.raw(Insn::new(
                        Opcode::MakeClass,
                        ra,
                        rb,
                        u8::from(c.has_heritage),
                        key.raw(),
                    ))
                });
                self.moves.clear();
                if insn.dst.is_some() && self.alloc.vreg_slot[insn.dst.index()] != NO_LOC {
                    let dst_loc = self
                        .alloc
                        .layout
                        .temp(self.alloc.vreg_slot[insn.dst.index()]);
                    self.moves.push((dst_loc, u32::from(ra)));
                }
                if c.proto_dst.is_some() && self.alloc.vreg_slot[c.proto_dst.index()] != NO_LOC {
                    let proto_loc = self
                        .alloc
                        .layout
                        .temp(self.alloc.vreg_slot[c.proto_dst.index()]);
                    self.moves.push((proto_loc, u32::from(rb)));
                }
                self.parallel_move_scratch()?;
            }
            HirOp::InstallFields { ctor, proto, init } => {
                let c = self.read_vreg(ctor)?;
                let p = self.read_vreg(proto)?;
                let i = self.read_vreg(init)?;
                self.emit(|b| b.abc(Opcode::InstallFields, c, p, i));
            }
            HirOp::InitFields { recv, ctor } => {
                let r = self.read_vreg(recv)?;
                let c = self.read_vreg(ctor)?;
                self.emit(|b| b.ab(Opcode::InitFields, r, c));
            }
            HirOp::RunStaticInit { ctor, init } => {
                let c = self.read_vreg(ctor)?;
                let i = self.read_vreg(init)?;
                self.emit(|b| b.ab(Opcode::RunStaticInit, c, i));
            }
            HirOp::CallStaticBlock(block_fn) => {
                let f = self.read_vreg(block_fn)?;
                self.emit(|b| b.a(Opcode::CallStaticBlock, f));
            }
            HirOp::GetSuper(home) => {
                let h = self.read_vreg(home)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.ab(Opcode::GetSuper, d, h));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::GetSuperValue { recv, base, key } => {
                let run = if let Some(b) = self.call_window_base(bb, ii, 3) {
                    b
                } else {
                    self.scratch_run(3)?
                };
                self.populate_consecutive(run, &[recv, base, key])?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                self.emit(|b| b.ab_int(Opcode::GetSuperValue, d, run, 0));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutSuperValue(idx) => {
                let sp = self.function.cold.super_puts[idx as usize];
                let run = if let Some(b) = self.call_window_base(bb, ii, 4) {
                    b
                } else {
                    self.scratch_run(4)?
                };
                self.populate_consecutive(run, &[sp.recv, sp.base, sp.key, sp.val])?;
                self.emit(|b| b.a(Opcode::PutSuperValue, run));
            }
            HirOp::InitPrivateName(local) => {
                let key = self.local_key(local)?;
                let loc = self.alloc.layout.local(local);
                if self.captured_locals[usize::from(local)] {
                    let s = self.rotating()?;
                    self.emit(|b| b.a_key(Opcode::NewPrivateName, s, key));
                    let cell = self.cell_operand(loc)?;
                    self.emit(|b| b.ab(Opcode::StoreCell, cell, s));
                } else {
                    self.on_local(loc, false, true, |b, a| {
                        b.a_key(Opcode::NewPrivateName, a, key)
                    })?;
                    self.checked.insert(loc);
                }
            }
            HirOp::InitPrivateMethod {
                local,
                home,
                method,
            } => {
                let h = self.read_vreg(home)?;
                let m = self.read_vreg(method)?;
                self.emit(|b| b.ab(Opcode::SetHomeObject, m, h));
                let key = self.local_key(local)?;
                let prefix = match self.function.local_info[usize::from(local)].kind {
                    ClosureVariableKind::PrivateGetter
                    | ClosureVariableKind::PrivateGetterSetter => 1,
                    ClosureVariableKind::PrivateSetter => 2,
                    _ => 0,
                };
                self.emit(|b| {
                    b.raw(Insn::new(
                        Opcode::NamePrivateMethod,
                        m,
                        0,
                        prefix,
                        key.raw(),
                    ))
                });
                let loc = self.alloc.layout.local(local);
                if self.captured_locals[usize::from(local)] {
                    let cell = self.cell_operand(loc)?;
                    self.emit(|b| b.ab(Opcode::StoreCell, cell, m));
                } else {
                    self.mov(loc, u32::from(m))?;
                    self.checked.insert(loc);
                }
            }
            HirOp::GetPrivate { obj, source } => {
                let kind = self.private_kind(source)?;
                let name_r = self.load_private(source)?;
                let o = self.read_vreg(obj)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                let op = match kind {
                    ClosureVariableKind::PrivateMethod => Opcode::GetPrivateMethod,
                    ClosureVariableKind::PrivateGetter
                    | ClosureVariableKind::PrivateGetterSetter => Opcode::CallPrivateGetter,
                    ClosureVariableKind::PrivateSetter => {
                        let msg = self.static_key("private class field has no getter")?;
                        self.emit(|b| b.key(Opcode::ThrowType, msg));
                        return Ok(());
                    }
                    _ => Opcode::GetPrivate,
                };
                self.emit(|b| b.abc(op, d, o, name_r));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::PutPrivate { obj, val, source } => {
                let kind = self.private_kind(source)?;
                let name_r = self.load_private(source)?;
                let o = self.read_vreg(obj)?;
                let v = self.read_vreg(val)?;
                let op = match kind {
                    ClosureVariableKind::PrivateSetter => Opcode::CallPrivateSetter,
                    ClosureVariableKind::PrivateField => Opcode::PutPrivate,
                    _ => {
                        let msg = self.static_key("private class field is read-only")?;
                        self.emit(|b| b.key(Opcode::ThrowType, msg));
                        return Ok(());
                    }
                };
                self.emit(|b| b.abc(op, o, v, name_r));
            }
            HirOp::DefinePrivate { obj, val, source } => {
                let name_r = self.load_private(source)?;
                let o = self.read_vreg(obj)?;
                let v = self.read_vreg(val)?;
                self.emit(|b| b.abc(Opcode::DefinePrivate, o, v, name_r));
            }
            HirOp::PrivateIn { obj, source } => {
                let kind = self.private_kind(source)?;
                let name_r = self.load_private(source)?;
                let o = self.read_vreg(obj)?;
                let (d, wide) = self.dest_for(bb, ii, insn.dst)?;
                let op = if kind == ClosureVariableKind::PrivateField {
                    Opcode::PrivateIn
                } else {
                    Opcode::PrivateBrandIn
                };
                self.emit(|b| b.abc(op, d, o, name_r));
                self.finish_dest(bb, ii, d, wide)?;
            }
            HirOp::ThrowDeleteSuper => {
                let msg = self.static_key("unsupported reference to 'super'")?;
                self.emit(|b| b.key(Opcode::ThrowReference, msg));
            }
            HirOp::EnterScope(_)
            | HirOp::PrepareCatchScope(_)
            | HirOp::LeaveScope(_)
            | HirOp::ImportMeta { .. }
            | HirOp::UnresolvedIdent(_)
            | HirOp::UnresolvedPrivate(_) => {
                return Err(LowerError::Internal(format!(
                    "unresolved HIR op {:?} reached backend",
                    insn.op
                )));
            }
        }
        Ok(())
    }

    fn emit_concat_n(
        &mut self,
        bb: BlockId,
        ii: usize,
        dst: VReg,
        operands: &[VReg],
    ) -> Result<(), LowerError> {
        let count = operands.len() as u32;
        if let Some(base) = self.call_window_base(bb, ii, count) {
            self.populate_consecutive(base, operands)?;
            let (d, wide) = self.dest_for(bb, ii, dst)?;
            self.emit(|b| b.ab_range(Opcode::ConcatN, d, base, count));
            self.finish_dest(bb, ii, d, wide)?;
            return Ok(());
        }
        // Fallback: pairwise Add if window is tight.
        let mut acc = self.read_vreg(operands[0])?;
        let (d, wide) = self.dest_for(bb, ii, dst)?;
        for &v in &operands[1..] {
            let r = self.read_vreg(v)?;
            self.emit(|b| b.abc(Opcode::Add, d, acc, r));
            acc = d;
        }
        self.finish_dest(bb, ii, d, wide)
    }

    fn emit_new_array(
        &mut self,
        bb: BlockId,
        ii: usize,
        dst: VReg,
        range: VRegRange,
    ) -> Result<(), LowerError> {
        let elems =
            &self.function.arg_pool[range.start as usize..(range.start + range.len) as usize];
        let count = elems.len();

        // Constant array literal fast path (`NewArrayK`).
        if count >= 2 {
            self.const_vals.clear();
            self.const_vals.reserve(count);
            let mut all_const = true;
            for &v in elems {
                match self.constant_core_value(v)? {
                    Some(cv) => self.const_vals.push(cv),
                    None => {
                        all_const = false;
                        break;
                    }
                }
            }
            if all_const {
                let first = self.pool.len() as u32;
                self.pool.extend_from_slice(&self.const_vals);
                self.const_vals.clear();
                let (d, wide) = self.dest_for(bb, ii, dst)?;
                self.emit(|b| b.a_const_range(Opcode::NewArrayK, d, first, count as u16));
                return self.finish_dest(bb, ii, d, wide);
            }
            self.const_vals.clear();
        }

        if count == 0 {
            let (d, wide) = self.dest_for(bb, ii, dst)?;
            self.emit(|b| b.ab_range(Opcode::NewArray, d, d, 0));
            return self.finish_dest(bb, ii, d, wide);
        }

        if let Some(base) = self.call_window_base(bb, ii, count as u32) {
            self.populate_consecutive(base, elems)?;
            let (d, wide) = self.dest_for(bb, ii, dst)?;
            self.emit(|b| b.ab_range(Opcode::NewArray, d, base, count as u32));
            return self.finish_dest(bb, ii, d, wide);
        }

        // Spilled / wide array literal: use scratch run if small, else build element-by-element.
        let (d, wide) = self.dest_for(bb, ii, dst)?;
        if (count as u32) < SCRATCH {
            let run = self.scratch_run(count as u32)?;
            self.populate_consecutive(run, elems)?;
            self.emit(|b| b.ab_range(Opcode::NewArray, d, run, count as u32));
        } else {
            // Use a fresh scratch register so `NewArray` never clobbers an operand
            // whose live interval ended at this instruction and shared register `d`.
            let arr = self.rotating()?;
            self.build_array_in(arr, elems)?;
            self.mov(u32::from(d), u32::from(arr))?;
        }
        self.finish_dest(bb, ii, d, wide)
    }

    fn build_array_in(&mut self, array_reg: u8, elems: &[VReg]) -> Result<(), LowerError> {
        self.emit(|b| b.ab_range(Opcode::NewArray, array_reg, array_reg, 0));
        let idx_reg = self.rotating()?;
        let val_reg = self.rotating()?;
        if idx_reg == array_reg || val_reg == array_reg || idx_reg == val_reg {
            return Err(LowerError::Internal(
                "array scratch registers overlapped".into(),
            ));
        }
        for (i, &v) in elems.iter().enumerate() {
            let pos = i32::try_from(i)
                .map_err(|_| LowerError::unsupported("arrays of more than 2^31 elements"))?;
            self.emit(|b| b.a_int(Opcode::LoadInt, idx_reg, pos));
            self.copy_vreg_into(u32::from(val_reg), v)?;
            self.emit(|b| b.abc(Opcode::DefineElem, array_reg, idx_reg, val_reg));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_call(
        &mut self,
        bb: BlockId,
        ii: usize,
        dst: VReg,
        op: Opcode,
        prefix: Option<VReg>,
        rest: &[VReg],
        fixed: usize,
        is_direct_eval: bool,
    ) -> Result<(), LowerError> {
        let prefix_len = usize::from(prefix.is_some());
        let count = prefix_len + rest.len();
        let argc = count
            .checked_sub(fixed)
            .ok_or_else(|| LowerError::Internal("call missing fixed operands".into()))?;
        let (d, wide) = self.dest_for(bb, ii, dst)?;

        if argc <= 255
            && let Some(base) = self.call_window_base(bb, ii, count as u32)
        {
            self.populate_consecutive_with_prefix(base, prefix, rest)?;
            let at = self.emit(|b| b.call(op, d, base, argc as u8));
            if is_direct_eval {
                self.direct_eval_sites.push(at);
            }
            return self.finish_dest(bb, ii, d, wide);
        }

        // Spilled / wide call: if small enough for scratch run, emit directly on scratch;
        // otherwise pack args into a dense array and emit CallSpread / NewSpread.
        if argc <= 255 && (count as u32) < SCRATCH {
            let run = self.scratch_run(count as u32)?;
            self.populate_consecutive_with_prefix(run, prefix, rest)?;
            let at = self.emit(|b| b.call(op, d, run, argc as u8));
            if is_direct_eval {
                self.direct_eval_sites.push(at);
            }
            return self.finish_dest(bb, ii, d, wide);
        }

        let operand_at = |i: usize| -> VReg {
            if let Some(p) = prefix {
                if i == 0 { p } else { rest[i - 1] }
            } else {
                rest[i]
            }
        };
        let (spread_op, callee_v, recv_v) = match op {
            Opcode::Call => (Opcode::CallSpread, operand_at(0), None),
            Opcode::CallMethod => (Opcode::CallSpread, operand_at(1), Some(operand_at(0))),
            Opcode::New => (Opcode::NewSpread, operand_at(0), Some(operand_at(1))),
            _ => {
                return Err(LowerError::Internal(format!(
                    "unexpected spilled call op {}",
                    op.name()
                )));
            }
        };
        let run = if let Some(b) = self.call_window_base(bb, ii, 3) {
            b
        } else {
            self.scratch_run(3)?
        };
        let rest_args = &rest[fixed - prefix_len..];
        self.build_array_in(run + 2, rest_args)?;
        self.copy_vreg_into(u32::from(run), callee_v)?;
        match recv_v {
            Some(rv) => self.copy_vreg_into(u32::from(run + 1), rv)?,
            None => self.load_pure_into(u32::from(run + 1), PureDef::Undefined)?,
        }
        let at = self.emit(|b| b.call(spread_op, d, run, 0));
        if is_direct_eval {
            self.direct_eval_sites.push(at);
        }
        self.finish_dest(bb, ii, d, wide)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_spread_call(
        &mut self,
        bb: BlockId,
        ii: usize,
        dst: VReg,
        op: Opcode,
        callee: VReg,
        recv_or_nt: Option<VReg>,
        args_arr: VReg,
        is_direct_eval: bool,
    ) -> Result<(), LowerError> {
        let run = if let Some(b) = self.call_window_base(bb, ii, 3) {
            b
        } else {
            self.scratch_run(3)?
        };
        if let Some(rv) = recv_or_nt {
            self.populate_consecutive(run, &[callee, rv, args_arr])?;
        } else {
            // Copy callee and args_arr, load undefined into run + 1.
            self.moves.clear();
            self.pure_loads.clear();
            for (off, v) in [(0u32, callee), (2u32, args_arr)] {
                let slot = u32::from(run) + off;
                if let Some(src) = self.vreg_direct_loc(v) {
                    self.moves.push((slot, src));
                } else if let Some(p) = self.plan.pure_def[v.index()] {
                    self.pure_loads.push((slot, p));
                }
            }
            self.parallel_move_scratch()?;
            self.emit_pure_loads_scratch()?;
            self.load_pure_into(u32::from(run + 1), PureDef::Undefined)?;
        }
        let (d, wide) = self.dest_for(bb, ii, dst)?;
        let at = self.emit(|b| b.call(op, d, run, 0));
        if is_direct_eval {
            self.direct_eval_sites.push(at);
        }
        self.finish_dest(bb, ii, d, wide)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_iter_call(
        &mut self,
        bb: BlockId,
        ii: usize,
        dst: VReg,
        missing_dst: VReg,
        iter: IterVar,
        arg: VReg,
        kind: u32,
    ) -> Result<(), LowerError> {
        let (rec, spilled) = self.iter_window(iter, true)?;
        let a = self.read_vreg(arg)?;
        let run = if let Some(b) = self.call_window_base(bb, ii, 2) {
            b
        } else {
            self.scratch_run(2)?
        };
        self.emit(|b| b.raw(Insn::new(Opcode::IterCall, run, rec, a, kind)));
        if spilled {
            self.store_iter_slots(iter, rec, 2..3)?;
        }
        self.moves.clear();
        if dst.is_some() && self.alloc.vreg_slot[dst.index()] != NO_LOC {
            self.moves.push((
                self.alloc.layout.temp(self.alloc.vreg_slot[dst.index()]),
                u32::from(run),
            ));
        }
        if missing_dst.is_some() && self.alloc.vreg_slot[missing_dst.index()] != NO_LOC {
            self.moves.push((
                self.alloc
                    .layout
                    .temp(self.alloc.vreg_slot[missing_dst.index()]),
                u32::from(run + 1),
            ));
        }
        self.parallel_move_scratch()
    }

    fn emit_yield(
        &mut self,
        bb: BlockId,
        ii: usize,
        op: Opcode,
        dst: VReg,
        kind_dst: VReg,
        val: VReg,
    ) -> Result<(), LowerError> {
        let run = if let Some(b) = self.call_window_base(bb, ii, 2) {
            b
        } else {
            self.scratch_run(2)?
        };
        self.copy_vreg_into(u32::from(run), val)?;
        self.emit(|b| b.a(op, run));
        self.moves.clear();
        if dst.is_some() && self.alloc.vreg_slot[dst.index()] != NO_LOC {
            self.moves.push((
                self.alloc.layout.temp(self.alloc.vreg_slot[dst.index()]),
                u32::from(run),
            ));
        }
        if kind_dst.is_some() && self.alloc.vreg_slot[kind_dst.index()] != NO_LOC {
            self.moves.push((
                self.alloc
                    .layout
                    .temp(self.alloc.vreg_slot[kind_dst.index()]),
                u32::from(run + 1),
            ));
        }
        self.parallel_move_scratch()
    }

    fn private_kind(&self, source: PrivateSource) -> Result<ClosureVariableKind, LowerError> {
        match source {
            PrivateSource::Local(local) => self
                .function
                .local_info
                .get(usize::from(local))
                .map(|i| i.kind)
                .ok_or_else(|| LowerError::Internal("private local out of range".into())),
            PrivateSource::Capture(slot) => self
                .function
                .closure_variables
                .get(usize::from(slot))
                .map(|v| v.kind)
                .ok_or_else(|| LowerError::Internal("private capture out of range".into())),
        }
    }

    fn load_private(&mut self, source: PrivateSource) -> Result<u8, LowerError> {
        match source {
            PrivateSource::Local(local) => {
                let loc = self.alloc.layout.local(local);
                if self.captured_locals[usize::from(local)] {
                    let cell = self.cell_operand(loc)?;
                    let r = self.rotating()?;
                    self.emit(|b| b.ab(Opcode::LoadCell, r, cell));
                    Ok(r)
                } else if Self::is_wide(loc) {
                    let r = self.rotating()?;
                    self.mov(u32::from(r), loc)?;
                    Ok(r)
                } else {
                    Self::r8(loc)
                }
            }
            PrivateSource::Capture(slot) => {
                let r = self.rotating()?;
                self.emit(|b| b.a_capture(Opcode::LoadCaptured, r, u32::from(slot)));
                Ok(r)
            }
        }
    }

    // ---- terminators ----

    fn emit_terminator(
        &mut self,
        bb: BlockId,
        term: HirTerminator,
        next_bb: Option<BlockId>,
    ) -> Result<(), LowerError> {
        match term {
            HirTerminator::Goto { target, args } => {
                self.emit_edge_moves(target, args)?;
                if args.is_empty() && self.invert_back_edge(bb, target, next_bb) {
                    return Ok(());
                }
                if next_bb != Some(target) {
                    self.emit_jump(|b| b.jump(Opcode::Jmp, 0), target);
                }
            }
            HirTerminator::Branch {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            } => {
                // Fused compare / nullish branch?
                if !self.plan.fused_branches.is_empty()
                    && let Some(&fused_i) = self.plan.fused_branches.get(&bb)
                {
                    let insn = self.function.blocks[bb.index()].ops[fused_i];
                    if insn.site != HirInsn::NO_SITE {
                        self.current_site = insn.site;
                    }
                    return self.emit_fused_branch(bb, insn.op, then_block, else_block, next_bb);
                }

                let c = self.read_vreg(cond)?;
                let then_noop = self.edge_moves_are_noop(then_block, then_args);
                let else_noop = self.edge_moves_are_noop(else_block, else_args);
                match (then_noop, else_noop) {
                    (true, true) => {
                        if next_bb == Some(then_block) {
                            let jpc =
                                self.emit_jump(|b| b.a_jump(Opcode::JFalse, c, 0), else_block);
                            if self.block_pc[bb.index()] == Some(jpc) {
                                self.block_head_exit[bb.index()] = else_block;
                            }
                        } else {
                            let jpc = self.emit_jump(|b| b.a_jump(Opcode::JTrue, c, 0), then_block);
                            if self.block_pc[bb.index()] == Some(jpc) {
                                self.block_head_exit[bb.index()] = then_block;
                            }
                            if next_bb != Some(else_block) {
                                self.emit_jump(|b| b.jump(Opcode::Jmp, 0), else_block);
                            }
                        }
                    }
                    (true, false) => {
                        self.emit_jump(|b| b.a_jump(Opcode::JTrue, c, 0), then_block);
                        self.emit_edge_moves(else_block, else_args)?;
                        if next_bb != Some(else_block) {
                            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), else_block);
                        }
                    }
                    (false, true) => {
                        self.emit_jump(|b| b.a_jump(Opcode::JFalse, c, 0), else_block);
                        self.emit_edge_moves(then_block, then_args)?;
                        if next_bb != Some(then_block) {
                            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), then_block);
                        }
                    }
                    (false, false) => {
                        let jump_else = self.emit(|b| b.a_jump(Opcode::JFalse, c, 0));
                        self.emit_edge_moves(then_block, then_args)?;
                        self.emit_jump(|b| b.jump(Opcode::Jmp, 0), then_block);
                        let else_pc = self.builder.pc();
                        self.builder.patch_target(jump_else, else_pc);
                        self.emit_edge_moves(else_block, else_args)?;
                        if next_bb != Some(else_block) {
                            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), else_block);
                        }
                    }
                }
            }
            HirTerminator::BranchNullish {
                val,
                nullish_block,
                nullish_args,
                non_nullish_block,
                non_nullish_args,
            } => {
                let v = self.read_vreg(val)?;
                let nullish_noop = self.edge_moves_are_noop(nullish_block, nullish_args);
                let non_nullish_noop =
                    self.edge_moves_are_noop(non_nullish_block, non_nullish_args);
                match (nullish_noop, non_nullish_noop) {
                    (true, true) => {
                        self.emit_jump(|b| b.a_jump(Opcode::JUndefinedOrNull, v, 0), nullish_block);
                        if next_bb != Some(non_nullish_block) {
                            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), non_nullish_block);
                        }
                    }
                    (true, false) => {
                        self.emit_jump(|b| b.a_jump(Opcode::JUndefinedOrNull, v, 0), nullish_block);
                        self.emit_edge_moves(non_nullish_block, non_nullish_args)?;
                        if next_bb != Some(non_nullish_block) {
                            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), non_nullish_block);
                        }
                    }
                    (false, true) => {
                        let jump_nullish = self.emit(|b| b.a_jump(Opcode::JUndefinedOrNull, v, 0));
                        self.emit_jump(|b| b.jump(Opcode::Jmp, 0), non_nullish_block);
                        let nullish_edge = self.builder.pc();
                        self.builder.patch_target(jump_nullish, nullish_edge);
                        self.emit_edge_moves(nullish_block, nullish_args)?;
                        if next_bb != Some(nullish_block) {
                            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), nullish_block);
                        }
                    }
                    (false, false) => {
                        let jump_nullish = self.emit(|b| b.a_jump(Opcode::JUndefinedOrNull, v, 0));
                        self.emit_edge_moves(non_nullish_block, non_nullish_args)?;
                        self.emit_jump(|b| b.jump(Opcode::Jmp, 0), non_nullish_block);
                        let nullish_edge = self.builder.pc();
                        self.builder.patch_target(jump_nullish, nullish_edge);
                        self.emit_edge_moves(nullish_block, nullish_args)?;
                        if next_bb != Some(nullish_block) {
                            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), nullish_block);
                        }
                    }
                }
            }
            HirTerminator::ForInNext {
                iter,
                body_block: key_block,
                done_block,
            } => {
                let iter_r = self.read_vreg(iter)?;
                let key_param = self.function.blocks[key_block.index()]
                    .params
                    .first()
                    .copied();
                let key_loc = key_param.and_then(|p| {
                    let s = self.alloc.vreg_slot[p.index()];
                    (s != NO_LOC).then(|| self.alloc.layout.temp(s))
                });
                match key_loc {
                    Some(loc) if Self::is_wide(loc) => {
                        let s = self.rotating()?;
                        let jpc = self.emit(|b| b.ab_jump(Opcode::ForInNext, s, iter_r, 0));
                        self.store_stubs.push((jpc, s, loc, key_block));
                    }
                    Some(loc) => {
                        let k = Self::r8(loc)?;
                        self.emit_jump(|b| b.ab_jump(Opcode::ForInNext, k, iter_r, 0), key_block);
                    }
                    None => {
                        let s = self.rotating()?;
                        self.emit_jump(|b| b.ab_jump(Opcode::ForInNext, s, iter_r, 0), key_block);
                    }
                }
                if next_bb != Some(done_block) {
                    self.emit_jump(|b| b.jump(Opcode::Jmp, 0), done_block);
                }
            }
            HirTerminator::Gosub {
                target,
                ret_var,
                ret_block,
            } => {
                let ret_loc = self.alloc.layout.ret_slot(ret_var);
                if Self::is_wide(ret_loc) {
                    let s = self.rotating()?;
                    let jpc = self.emit(|b| b.a_jump(Opcode::Gosub, s, 0));
                    self.store_stubs.push((jpc, s, ret_loc, target));
                } else {
                    let r = Self::r8(ret_loc)?;
                    self.emit_jump(|b| b.a_jump(Opcode::Gosub, r, 0), target);
                }
                if next_bb != Some(ret_block) {
                    self.emit_jump(|b| b.jump(Opcode::Jmp, 0), ret_block);
                }
            }
            HirTerminator::Ret { ret_var: rv } => {
                let ret_loc = self.alloc.layout.ret_slot(rv);
                self.on_local(ret_loc, true, false, |b, a| b.a(Opcode::Ret, a))?;
            }
            HirTerminator::Return(val) => {
                if matches!(self.plan.pure_def[val.index()], Some(PureDef::Undefined)) {
                    self.emit(|b| b.op(Opcode::ReturnUndefined));
                } else {
                    let v = self.read_vreg(val)?;
                    self.emit(|b| b.a(Opcode::Return, v));
                }
            }
            HirTerminator::ReturnDerived { val, this_local } => {
                let v = self.read_vreg(val)?;
                // `CheckDerivedReturn(value, this)` overwrites `value` when `value` is `undefined`!
                let out = if self
                    .vreg_direct_loc(val)
                    .is_some_and(|l| l < self.alloc.layout.temp_base)
                {
                    let s = self.rotating()?;
                    self.emit(|b| b.ab(Opcode::Mov, s, v));
                    s
                } else {
                    v
                };
                let this_loc = self.alloc.layout.local(this_local);
                let this_r = if self.captured_locals[usize::from(this_local)] {
                    let cell = self.cell_operand(this_loc)?;
                    let r = self.rotating()?;
                    self.emit(|b| b.ab(Opcode::LoadCell, r, cell));
                    r
                } else if Self::is_wide(this_loc) {
                    let r = self.rotating()?;
                    self.mov(u32::from(r), this_loc)?;
                    r
                } else {
                    Self::r8(this_loc)?
                };
                self.emit(|b| b.ab(Opcode::CheckDerivedReturn, out, this_r));
                self.emit(|b| b.a(Opcode::Return, out));
            }
            HirTerminator::Throw(val) => {
                let v = self.read_vreg(val)?;
                self.emit(|b| b.a(Opcode::Throw, v));
            }
            HirTerminator::ThrowConstAssign(name) | HirTerminator::ThrowRedeclaration(name) => {
                let key = self.name_key(name)?;
                self.emit(|b| b.key(Opcode::ThrowConstAssign, key));
            }
            HirTerminator::ThrowDeleteSuper => {
                let msg = self.static_key("unsupported reference to 'super'")?;
                self.emit(|b| b.key(Opcode::ThrowReference, msg));
            }
            HirTerminator::ThrowIteratorMissingThrow => {
                let msg = self.static_key("iterator does not have a throw method")?;
                self.emit(|b| b.key(Opcode::ThrowType, msg));
            }
            HirTerminator::Unreachable => {
                self.emit(|b| b.op(Opcode::ReturnUndefined));
            }
        }
        Ok(())
    }

    fn emit_fused_branch(
        &mut self,
        bb: BlockId,
        op: HirOp,
        then_block: BlockId,
        else_block: BlockId,
        next_bb: Option<BlockId>,
    ) -> Result<(), LowerError> {
        match op {
            HirOp::Unary {
                op: UnaryOp::IsUndefinedOrNull,
                src,
            } => {
                let s = self.read_vreg(src)?;
                self.emit_jump(|b| b.a_jump(Opcode::JUndefinedOrNull, s, 0), then_block);
                if next_bb != Some(else_block) {
                    self.emit_jump(|b| b.jump(Opcode::Jmp, 0), else_block);
                }
                Ok(())
            }
            HirOp::Compare { op, lhs, rhs } => {
                // Jump to `else_block` if `then_block` is next (so loop bodies fall straight in!).
                let (taken_when, jump_target, fall_target) = if next_bb == Some(then_block) {
                    (false, else_block, then_block)
                } else {
                    (true, then_block, else_block)
                };
                let short = |v: VReg| match self.plan.pure_def[v.index()] {
                    Some(PureDef::Int(n)) => i16::try_from(n).ok(),
                    _ => None,
                };
                let (cmp, reg_v, imm) = match (short(lhs), short(rhs)) {
                    (_, Some(n)) => (op, lhs, Some(n)),
                    (Some(n), None) => (cmp_mirrored(op), rhs, Some(n)),
                    (None, None) => (op, lhs, None),
                };
                let jpc = if let Some(n) = imm {
                    let r = self.read_vreg(reg_v)?;
                    let jop = cmp_jump_op(cmp, taken_when, true);
                    self.emit_jump(|b| b.a_short_jump(jop, r, n, 0), jump_target)
                } else {
                    let l = self.read_vreg(lhs)?;
                    let r = self.read_vreg(rhs)?;
                    let jop = cmp_jump_op(cmp, taken_when, false);
                    self.emit_jump(|b| b.ab_jump(jop, l, r, 0), jump_target)
                };
                if self.block_pc[bb.index()] == Some(jpc) {
                    self.block_head_exit[bb.index()] = jump_target;
                }
                if next_bb != Some(fall_target) {
                    self.emit_jump(|b| b.jump(Opcode::Jmp, 0), fall_target);
                }
                Ok(())
            }
            _ => Err(LowerError::Internal("unexpected op in fused branch".into())),
        }
    }

    /// Back-edge loop inversion: if jumping back to a loop header whose first
    /// instruction is a single compare-jump out of the loop (and same region,
    /// no block params), repeat the negated test jumping directly to `head + 1`.
    fn invert_back_edge(
        &mut self,
        from_bb: BlockId,
        target: BlockId,
        next_bb: Option<BlockId>,
    ) -> bool {
        let exit = self.block_head_exit[target.index()];
        if exit == BlockId::NONE {
            return false;
        }
        let Some(head) = self.block_pc[target.index()] else {
            return false;
        };
        if !self.function.blocks[target.index()].params.is_empty() {
            return false;
        }
        if self.function.blocks[from_bb.index()].region
            != self.function.blocks[target.index()].region
        {
            return false;
        }
        let Some(&test) = self.builder.code().get(head as usize) else {
            return false;
        };
        let Some(negated) = negated_jump(test.op) else {
            return false;
        };
        // Only invert if the loop header is a single compare-jump whose fallthrough
        // (`head + 1`) is the loop body (not a `Jmp` to another block).
        if self
            .builder
            .code()
            .get(head as usize + 1)
            .is_some_and(|i| i.op == Opcode::Jmp)
        {
            return false;
        }
        let mut repeat = test;
        repeat.op = negated;
        repeat.imm = head + 1;
        self.emit(|b| b.raw(repeat));
        if next_bb != Some(exit) {
            self.emit_jump(|b| b.jump(Opcode::Jmp, 0), exit);
        }
        true
    }

    // ---- finish unit ----

    fn finish(
        mut self,
        parent: Option<&ParentCaptureSummary>,
        children: Vec<CodeUnitId>,
        flags_scan: FuncOpFlags,
    ) -> Result<(CodeUnit, Vec<CoreValue>), LowerError> {
        // 1. Patch all block jumps.
        for &(at, target) in &self.fixups {
            let label = self.block_pc[target.index()].ok_or_else(|| {
                LowerError::Internal(format!("jump to {:?} has no label", target))
            })?;
            self.builder.patch_target(at, label);
        }

        // 2. Emit store stubs for spilled `ForInNext` / `Gosub`.
        for i in 0..self.store_stubs.len() {
            let (at, reg, dest_loc, target) = self.store_stubs[i];
            let label = self.block_pc[target.index()].ok_or_else(|| {
                LowerError::Internal(format!("stub target {:?} has no label", target))
            })?;
            let origin_site = self.origin_sites[at as usize];
            let origin_reg = self.origin_regions[at as usize];
            self.current_site = origin_site;
            self.current_region = origin_reg;
            let start = self.builder.pc();
            let (spill, slot) = self.spill_slot(dest_loc)?;
            self.emit(|b| b.ab_int(Opcode::StoreSlot, reg, spill, slot));
            self.emit(|b| b.jump(Opcode::Jmp, label));
            self.builder.patch_target(at, start);
        }

        // 3. Emit iterator-close-on-throw stubs and spilled catch-param stubs.
        let nregions = self.function.regions.len();
        if nregions > 0 {
            self.region_dest.clear();
            self.region_dest.resize(nregions, None);
            self.region_used.clear();
            self.region_used.resize(nregions, false);
            for &r in &self.origin_regions {
                let mut cur = r;
                while !cur.is_none() {
                    if self.region_used[cur.index()] {
                        break;
                    }
                    self.region_used[cur.index()] = true;
                    cur = self.function.regions[cur.index()].parent;
                }
            }

            for ri in 0..nregions {
                if !self.region_used[ri] {
                    continue;
                }
                let reg_info = self.function.regions[ri];
                match reg_info.kind {
                    HirRegionKind::Iterator { iter } => {
                        self.current_region = reg_info.parent;
                        self.current_site = if reg_info.opened_site != HirInsn::NO_SITE {
                            reg_info.opened_site
                        } else {
                            self.function.source.definition.get()
                        };
                        self.next_scratch = 0;
                        let start = self.builder.pc();
                        let (rec, _) = self.iter_window(iter, true)?;
                        let thrown = self.rotating()?;
                        self.emit(|b| b.ab(Opcode::IterCloseThrow, rec, thrown));
                        self.emit(|b| b.a(Opcode::Throw, thrown));
                        self.region_dest[ri] = Some((start, u16::from(thrown)));
                    }
                    HirRegionKind::Catch { handler } => {
                        // Elide pure pass-through catch handlers (e.g. `try..catch` without
                        // `finally` whose catch-body cleanup block only forwards via empty
                        // `Goto`s to `Throw(exc_param)`).
                        if self.is_passthrough_rethrow(handler) {
                            continue;
                        }
                        let target_pc = self.block_pc[handler.index()].ok_or_else(|| {
                            LowerError::Internal(format!(
                                "catch handler {:?} has no label",
                                handler
                            ))
                        })?;
                        let exc_loc = self.function.blocks[handler.index()]
                            .params
                            .first()
                            .and_then(|&p| {
                                let s = self.alloc.vreg_slot[p.index()];
                                (s != NO_LOC).then(|| self.alloc.layout.temp(s))
                            });
                        match exc_loc {
                            Some(loc) if Self::is_wide(loc) => {
                                self.current_region = self.function.blocks[handler.index()].region;
                                self.current_site = self.function.source.definition.get();
                                self.next_scratch = 0;
                                self.current_scratch_base = self.alloc.num_temps;
                                let reg = self.rotating()?;
                                let (spill, slot) = self.spill_slot(loc)?;
                                let start = self.builder.pc();
                                self.emit(|b| b.ab_int(Opcode::StoreSlot, reg, spill, slot));
                                self.emit(|b| b.jump(Opcode::Jmp, target_pc));
                                self.region_dest[ri] = Some((start, u16::from(reg)));
                            }
                            Some(loc) => {
                                self.region_dest[ri] = Some((target_pc, Self::r8(loc)? as u16));
                            }
                            None => {
                                // Catch block does not use the exception value: receive in top/scratch reg.
                                let r = if self.alloc.layout.temps_spilled() {
                                    Self::r8(
                                        self.alloc.layout.temp_base
                                            + self.alloc.layout.temp_registers
                                            + 1,
                                    )?
                                } else {
                                    let slot = self.alloc.num_temps;
                                    self.max_temp_used = self.max_temp_used.max(slot + 1);
                                    Self::r8(self.alloc.layout.temp_base + slot)?
                                };
                                self.region_dest[ri] = Some((target_pc, u16::from(r)));
                            }
                        }
                    }
                }
            }

            // 4. Build handler table (innermost regions first).
            self.emit_handlers();
        }

        // 5. Compute register_count & unit flags.
        let layout = self.alloc.layout;
        let register_count = if !layout.temps_spilled() {
            layout.temp_base + self.max_temp_used
        } else {
            layout.temp_base + layout.temp_registers + SCRATCH
        };
        let register_count = u16::try_from(register_count)
            .map_err(|_| LowerError::unsupported("functions with more than 65535 registers"))?;
        let local_count =
            u16::try_from(layout.total_locals + u32::from(layout.new_target.is_some()))
                .map_err(|_| LowerError::unsupported("functions with more than 65535 locals"))?;
        let mut header = function_header(
            self.runtime,
            self.function,
            self.names,
            self.source,
            self.cache,
            parent,
            self.inferred_name.as_ref(),
            self.is_script,
            FuncOpFlags {
                has_new_target: layout.new_target.is_some(),
                ..flags_scan
            },
        )?;
        if header.flags & (flags::CONSTRUCTOR | flags::DERIVED) == flags::CONSTRUCTOR {
            header.this_slots = self.this_keys.len() as u16;
        }
        let (positions, definition) = self.build_positions()?;
        self.builder.mark_back_edges();

        let mut unit = self.builder.finish(UnitLayout {
            register_count,
            local_count,
            constant_count: self.pool.len() as u32,
            spill_register: layout.spill.map(|(r, _)| r as u16),
            spill_slots: match layout.spill {
                Some((_, slots)) => u16::try_from(slots).map_err(|_| {
                    LowerError::unsupported("functions with more than 65535 spill slots")
                })?,
                None => 0,
            },
            children,
            ..header
        });
        if !positions.is_empty() || definition.is_some() || !self.direct_eval_sites.is_empty() {
            let meta = unit.metadata_mut();
            meta.positions = positions;
            meta.definition = definition;
            meta.direct_eval_sites = self.direct_eval_sites.into();
        }
        // Return reusable scratch buffers to `TreeCache` (drop oversized buffers
        // so one huge function does not pin memory across the rest of the tree).
        shrink_set_if_oversized(&mut self.checked, MAX_MAP_SCRATCH_CAP);
        shrink_map_if_oversized(&mut self.literal_creator_pc, MAX_MAP_SCRATCH_CAP);
        shrink_set_if_oversized(&mut self.this_keys, MAX_MAP_SCRATCH_CAP);

        let scratch = &mut self.cache.scratch;
        scratch.plan = self.plan.recycle();
        scratch.rpo = recycle_vec(self.rpo, MAX_SCRATCH_CAP);
        scratch.block_pc = recycle_vec(self.block_pc, MAX_SCRATCH_CAP);
        scratch.fixups = recycle_vec(self.fixups, MAX_SCRATCH_CAP);
        scratch.block_head_exit = recycle_vec(self.block_head_exit, MAX_SCRATCH_CAP);
        scratch.origin_sites = recycle_vec(self.origin_sites, MAX_SCRATCH_CAP);
        scratch.origin_regions = recycle_vec(self.origin_regions, MAX_SCRATCH_CAP);
        scratch.checked = self.checked;
        scratch.literal_creator_pc = self.literal_creator_pc;
        scratch.pool_index = recycle_vec(self.pool_index, MAX_SCRATCH_CAP);
        scratch.name_keys = recycle_vec(self.name_keys, MAX_SCRATCH_CAP);
        scratch.local_keys = recycle_vec(self.local_keys, MAX_SCRATCH_CAP);
        scratch.child_ordinal = recycle_vec(self.child_ordinal, MAX_SCRATCH_CAP);
        scratch.this_keys = self.this_keys;
        scratch.store_stubs = recycle_vec(self.store_stubs, MAX_SMALL_SCRATCH_CAP);
        scratch.moves = recycle_vec(self.moves, MAX_SMALL_SCRATCH_CAP);
        scratch.pure_loads = recycle_vec(self.pure_loads, MAX_SMALL_SCRATCH_CAP);
        scratch.const_vals = recycle_vec(self.const_vals, MAX_SMALL_SCRATCH_CAP);
        scratch.positions = recycle_vec(self.positions, MAX_SCRATCH_CAP);
        scratch.region_dest = recycle_vec(self.region_dest, MAX_SMALL_SCRATCH_CAP);
        scratch.region_used = recycle_vec(self.region_used, MAX_SMALL_SCRATCH_CAP);
        scratch.handler_entries = recycle_vec(self.handler_entries, MAX_SMALL_SCRATCH_CAP);
        scratch.handler_open = recycle_vec(self.handler_open, MAX_SMALL_SCRATCH_CAP);
        scratch.handler_chain = recycle_vec(self.handler_chain, MAX_SMALL_SCRATCH_CAP);
        if scratch.captured_arguments.capacity() == 0 {
            scratch.captured_arguments =
                recycle_vec(self.captured_arguments, MAX_SMALL_SCRATCH_CAP);
        }
        if scratch.captured_locals.capacity() == 0 {
            scratch.captured_locals = recycle_vec(self.captured_locals, MAX_SMALL_SCRATCH_CAP);
        }
        Ok((unit, self.pool))
    }

    fn is_passthrough_rethrow(&self, handler: BlockId) -> bool {
        let Some(&exc_param) = self.function.blocks[handler.index()].params.first() else {
            return false;
        };
        let mut cur = handler;
        let mut steps = 0;
        while steps < 8 {
            steps += 1;
            let b = &self.function.blocks[cur.index()];
            if !b.ops.is_empty() {
                return false;
            }
            match b.term {
                HirTerminator::Throw(v) => return v == exc_param,
                HirTerminator::Goto { target, args } if args.is_empty() => {
                    cur = target;
                }
                _ => return false,
            }
        }
        false
    }

    fn emit_handlers(&mut self) {
        self.handler_entries.clear();
        self.handler_open.clear();
        self.handler_chain.clear();

        let close = |open: &mut Vec<(RegionId, u32)>,
                     keep: usize,
                     end: u32,
                     region_dest: &[Option<(u32, u16)>],
                     entries: &mut Vec<(usize, Handler)>| {
            while open.len() > keep {
                let (reg, start) = open.pop().expect("open region");
                if let Some((target, register)) = region_dest[reg.index()] {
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
            }
        };

        for (pc, &innermost) in self.origin_regions.iter().enumerate() {
            if self.handler_open.last().map(|&(r, _)| r) == Some(innermost)
                || (self.handler_open.is_empty() && innermost.is_none())
            {
                continue;
            }
            self.handler_chain.clear();
            let mut cur = innermost;
            while !cur.is_none() {
                self.handler_chain.push(cur);
                cur = self.function.regions[cur.index()].parent;
            }
            self.handler_chain.reverse(); // outermost -> innermost
            let mut keep = 0;
            while keep < self.handler_open.len()
                && keep < self.handler_chain.len()
                && self.handler_open[keep].0 == self.handler_chain[keep]
            {
                keep += 1;
            }
            close(
                &mut self.handler_open,
                keep,
                pc as u32,
                &self.region_dest,
                &mut self.handler_entries,
            );
            for &reg in &self.handler_chain[keep..] {
                self.handler_open.push((reg, pc as u32));
            }
        }
        close(
            &mut self.handler_open,
            0,
            self.origin_regions.len() as u32,
            &self.region_dest,
            &mut self.handler_entries,
        );
        self.handler_entries
            .sort_by_key(|&(nesting, h)| (std::cmp::Reverse(nesting), h.start));
        for &(_, handler) in &self.handler_entries {
            self.builder.handler(handler);
        }
    }

    #[allow(clippy::type_complexity)]
    fn build_positions(
        &mut self,
    ) -> Result<(Box<[SourcePosition]>, Option<(u32, u32)>), LowerError> {
        let Some(index) = self.source_index else {
            return Ok((Box::new([]), None));
        };
        let def_lc = index
            .locate(self.function.source.definition)
            .map_err(|e| LowerError::Internal(e.to_string()))?;
        let definition = def_lc.one_based();

        self.positions.clear();
        let mut cursor = index.cursor();
        let mut last_offset = u32::MAX;
        for (pc, &off) in self.origin_sites.iter().enumerate() {
            if off == last_offset || off == HirInsn::NO_SITE {
                continue;
            }
            last_offset = off;
            let Ok(so) = SourceOffset::try_from_usize(off as usize) else {
                continue;
            };
            let Ok(lc) = cursor.locate(so) else {
                continue;
            };
            let Some((line, column)) = lc.one_based() else {
                continue;
            };
            if self
                .positions
                .last()
                .is_some_and(|last| (last.line, last.column) == (line, column))
            {
                continue;
            }
            self.positions.push(SourcePosition {
                pc: pc as u32,
                line,
                column,
            });
        }
        let boxed = if self.positions.is_empty() {
            Box::new([])
        } else if self.positions.capacity() > MAX_SCRATCH_CAP {
            // Oversized buffer will be dropped on recycle anyway; convert
            // in-place to avoid holding both the Vec and Box live at peak.
            std::mem::take(&mut self.positions).into_boxed_slice()
        } else {
            Box::<[SourcePosition]>::from(self.positions.as_slice())
        };
        Ok((boxed, definition))
    }
}

/// The observable closure metadata is identical before and after the first call.
#[allow(clippy::too_many_arguments)]
fn function_header(
    runtime: &mut Compiler<'_>,
    function: &HirFunction,
    names: &mut crate::engine::compiler::names::NameTable,
    source: &crate::source::text::SourceText,
    cache: &mut TreeCache,
    parent: Option<&ParentCaptureSummary>,
    inferred_name: Option<&JsString>,
    is_script: bool,
    flags_scan: FuncOpFlags,
) -> Result<UnitLayout, LowerError> {
    let parameter_count = u16::try_from(function.parameters.len())
        .map_err(|_| LowerError::unsupported("too many parameters"))?;

    let class_constructor = flags_scan.has_check_ctor;
    let constructor_kind = if function.execution_kind != ExecutionKind::Normal {
        ConstructorKind::None
    } else if function.derived_class_constructor {
        ConstructorKind::Derived
    } else if matches!(function.kind, FunctionKind::Ordinary) || function.class_constructor {
        ConstructorKind::Base
    } else {
        ConstructorKind::None
    };
    let has_prototype = matches!(
        (function.kind, function.execution_kind),
        (FunctionKind::Ordinary, ExecutionKind::Normal)
            | (_, ExecutionKind::Generator | ExecutionKind::AsyncGenerator)
    );
    let mut unit_flags = 0u16;
    if function.strict {
        unit_flags |= flags::STRICT;
    }
    match constructor_kind {
        ConstructorKind::Base => unit_flags |= flags::CONSTRUCTOR,
        ConstructorKind::Derived => unit_flags |= flags::CONSTRUCTOR | flags::DERIVED,
        ConstructorKind::None => {}
    }
    if class_constructor {
        unit_flags |= flags::CLASS_CONSTRUCTOR;
    }
    if flags_scan.has_new_target {
        unit_flags |= flags::NEW_TARGET;
    }
    match function.execution_kind {
        ExecutionKind::Normal => {}
        ExecutionKind::Generator => unit_flags |= flags::GENERATOR,
        ExecutionKind::Async => unit_flags |= flags::ASYNC,
        ExecutionKind::AsyncGenerator => unit_flags |= flags::GENERATOR | flags::ASYNC,
    }
    if has_prototype && !class_constructor {
        unit_flags |= flags::PROTOTYPE;
    }
    if is_script {
        unit_flags |= flags::SCRIPT;
    }
    if matches!(function.kind, FunctionKind::Module) {
        unit_flags |= flags::MODULE;
    }
    if is_script && matches!(function.kind, FunctionKind::Eval(_)) {
        unit_flags |= flags::EVAL;
    }
    if flags_scan.has_arguments_or_rest {
        unit_flags |= flags::ARGUMENTS;
    }
    if function.class_private_brand {
        unit_flags |= flags::BRAND;
    }

    let length = if function.rest_pattern_start == Some(0)
        && function.parameters.is_empty()
        && function.locals.is_empty()
        && !flags_scan.has_pseudo_ops
    {
        0
    } else {
        u16::try_from(function.defined_argument_count)
            .map_err(|_| LowerError::unsupported("too many arguments"))?
    };

    let authored_name = function
        .function_name
        .map(|id| {
            names
                .js_string(id)
                .map_err(|e| LowerError::Internal(e.to_string()))
        })
        .transpose()?;
    let name_for_atom = match authored_name.as_ref() {
        Some(s) if !s.is_empty() => Some(s.clone()),
        _ => inferred_name.cloned(),
    };
    let name_atom = match name_for_atom {
        Some(s) => Some(
            cache
                .atom_value(runtime, &s)?
                .as_string()
                .ok_or_else(|| LowerError::Internal("function name atom is not string".into()))?,
        ),
        None => None,
    };
    let debug_name = authored_name
        .as_ref()
        .map(|s| match s.flat_latin1() {
            Some(bytes) if bytes.is_ascii() => {
                String::from_utf8(bytes.to_vec()).expect("ASCII is UTF-8")
            }
            _ => String::from_utf16_lossy(&string_units(s)),
        })
        .unwrap_or_default();

    let source_bytes =
        if cache.debug_info == DebugInfoMode::Full && !is_script {
            function.source.range.as_ref().map(|r| {
                Box::<[u8]>::from(&source.raw_bytes()[r.start.as_usize()..r.end.as_usize()])
            })
        } else {
            None
        };

    let captures = build_captures(function, parent)?;

    Ok(UnitLayout {
        register_count: parameter_count.saturating_add(1),
        parameter_count,
        local_count: 0,
        flags: unit_flags,
        this_slots: 0,
        constant_count: 0,
        spill_register: None,
        spill_slots: 0,
        children: Vec::new(),
        captures,
        name: debug_name,
        name_atom,
        length,
        source: source_bytes,
        filename: cache.filename.clone(),
    })
}

fn build_captures(
    function: &HirFunction,
    parent: Option<&ParentCaptureSummary>,
) -> Result<Vec<Capture>, LowerError> {
    let mut captures = Vec::with_capacity(function.closure_variables.len());
    let r16 = |idx: u32| {
        u16::try_from(idx)
            .map_err(|_| LowerError::unsupported("functions with more than 65535 registers"))
    };
    for var in &function.closure_variables {
        let capture = match var.source {
            ClosureSource::ParentLocal(local) => {
                let parent =
                    parent.ok_or_else(|| LowerError::Internal("script local captured".into()))?;
                let loc = parent.local_location(local);
                if loc >= SPILLED {
                    Capture::Slot(r16(loc - SPILLED)?)
                } else {
                    Capture::Register(r16(loc)?)
                }
            }
            ClosureSource::ParentArgument(arg) => Capture::Register(r16(1 + u32::from(arg))?),
            ClosureSource::ParentClosure(idx) => Capture::Outer(idx),
            ClosureSource::Global
            | ClosureSource::GlobalDeclaration
            | ClosureSource::ParentGlobal(_)
            | ClosureSource::ModuleDeclaration
            | ClosureSource::ModuleImport
            | ClosureSource::ModuleImportCollision
            | ClosureSource::ModuleImportMeta => Capture::None,
        };
        captures.push(capture);
    }
    Ok(captures)
}

fn cmp_value_op(op: CmpOp) -> Opcode {
    match op {
        CmpOp::Lt => Opcode::Lt,
        CmpOp::Lte => Opcode::Lte,
        CmpOp::Gt => Opcode::Gt,
        CmpOp::Gte => Opcode::Gte,
        CmpOp::Eq => Opcode::Eq,
        CmpOp::Neq => Opcode::Neq,
        CmpOp::StrictEq => Opcode::StrictEq,
        CmpOp::StrictNeq => Opcode::StrictNeq,
    }
}

fn cmp_mirrored(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Lte => CmpOp::Gte,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Gte => CmpOp::Lte,
        sym => sym,
    }
}

fn cmp_jump_op(op: CmpOp, taken_when: bool, immediate: bool) -> Opcode {
    use Opcode as O;
    let (reg, imm) = match (op, taken_when) {
        (CmpOp::Lt, true) => (O::JLt, O::JLtI),
        (CmpOp::Lte, true) => (O::JLte, O::JLteI),
        (CmpOp::Gt, true) => (O::JGt, O::JGtI),
        (CmpOp::Gte, true) => (O::JGte, O::JGteI),
        (CmpOp::Lt, false) => (O::JNlt, O::JNltI),
        (CmpOp::Lte, false) => (O::JNlte, O::JNlteI),
        (CmpOp::Gt, false) => (O::JNgt, O::JNgtI),
        (CmpOp::Gte, false) => (O::JNgte, O::JNgteI),
        (CmpOp::Eq, true) | (CmpOp::Neq, false) => (O::JEq, O::JEqI),
        (CmpOp::Neq, true) | (CmpOp::Eq, false) => (O::JNeq, O::JNeqI),
        (CmpOp::StrictEq, true) | (CmpOp::StrictNeq, false) => (O::JStrictEq, O::JStrictEqI),
        (CmpOp::StrictNeq, true) | (CmpOp::StrictEq, false) => (O::JStrictNeq, O::JStrictNeqI),
    };
    if immediate { imm } else { reg }
}

fn negated_jump(op: Opcode) -> Option<Opcode> {
    use Opcode::*;
    Some(match op {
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
    })
}

fn method_flags(kind: DefineMethodKind, enumerable: bool) -> u32 {
    use oxide_core::bytecode::opcode::method;
    let k = match kind {
        DefineMethodKind::Method => 0,
        DefineMethodKind::Getter => method::GETTER,
        DefineMethodKind::Setter => method::SETTER,
    };
    k | if enumerable { method::ENUMERABLE } else { 0 }
}

fn is_tagged_int_atom(string: &JsString) -> bool {
    let len = string.len();
    if len == 0 || len > 10 {
        return false;
    }
    let mut value: u64 = 0;
    for (index, unit) in string.utf16_units().enumerate() {
        let Some(digit) = unit.checked_sub(u16::from(b'0')).filter(|d| *d <= 9) else {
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
