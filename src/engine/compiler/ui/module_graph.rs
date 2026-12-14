//! Single-frontend multi-module graph resolution, embedded `packages/perceus-ui/src/**`
//! loader (`D15`), `ModuleRole` classification (`D18`), compile-time `defineTheme`
//! evaluation (`Implementation §2.9`), and `PUI7xx` / `PUI201` static checks
//! (`docs/perceus-ui/implementation.md#23-the-module-graph`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::{ClosureSource, ClosureVariableName};
use crate::engine::code::module::{ModuleExportTarget, ModuleImportName};
use crate::engine::compiler::lexer::{Position, Span};
use crate::engine::compiler::model::ir::function::FunctionTree;
use crate::engine::compiler::model::ir::{FunctionId, IrConstant, IrOp, SpannedIrOp};
use crate::engine::compiler::module::{ModuleBindingId, ModuleDeclarationOrigin};
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiRelatedSpan, UiSpan};
use crate::engine::compiler::ui::front_end::{
    UiMarkKind, UiTypeExpr, parse_and_resolve_ui_module_owned,
};
use crate::engine::value::PrimitiveValue;

pub type ModuleId = usize;

/// Virtual prefix representing embedded `packages/perceus-ui/src/**` files (`D15`).
pub const EMBEDDED_PKG_PREFIX: &str = "/__perceus_ui__";

/// Authoritative embedded `packages/perceus-ui/src/**` files (`D15` — zero duplicate JS strings!).
pub const EMBEDDED_PERCEUS_UI_FILES: &[(&str, &str)] = &[
    (
        "/__perceus_ui__/index.ts",
        include_str!("../../../../packages/perceus-ui/src/index.ts"),
    ),
    (
        "/__perceus_ui__/types.ts",
        include_str!("../../../../packages/perceus-ui/src/types.ts"),
    ),
    (
        "/__perceus_ui__/jsx-runtime.ts",
        include_str!("../../../../packages/perceus-ui/src/jsx-runtime.ts"),
    ),
    (
        "/__perceus_ui__/jsx-dev-runtime.ts",
        include_str!("../../../../packages/perceus-ui/src/jsx-dev-runtime.ts"),
    ),
    (
        "/__perceus_ui__/nav.tsx",
        include_str!("../../../../packages/perceus-ui/src/nav.tsx"),
    ),
    (
        "/__perceus_ui__/kit.tsx",
        include_str!("../../../../packages/perceus-ui/src/kit.tsx"),
    ),
    (
        "/__perceus_ui__/test.ts",
        include_str!("../../../../packages/perceus-ui/src/test.ts"),
    ),
    (
        "/__perceus_ui__/kernel/index.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/index.ts"),
    ),
    (
        "/__perceus_ui__/kernel/constants.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/constants.ts"),
    ),
    (
        "/__perceus_ui__/kernel/slots.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/slots.ts"),
    ),
    (
        "/__perceus_ui__/kernel/node_tree.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/node_tree.ts"),
    ),
    (
        "/__perceus_ui__/kernel/host_ops.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/host_ops.ts"),
    ),
    (
        "/__perceus_ui__/kernel/cmd_buf.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/cmd_buf.ts"),
    ),
    (
        "/__perceus_ui__/kernel/queue.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/queue.ts"),
    ),
    (
        "/__perceus_ui__/kernel/ports.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/ports.ts"),
    ),
    (
        "/__perceus_ui__/kernel/lists.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/lists.ts"),
    ),
    (
        "/__perceus_ui__/kernel/timers_subs.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/timers_subs.ts"),
    ),
    (
        "/__perceus_ui__/kernel/input.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/input.ts"),
    ),
    (
        "/__perceus_ui__/kernel/codecs.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/codecs.ts"),
    ),
    (
        "/__perceus_ui__/kernel/aot.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/aot.ts"),
    ),
    (
        "/__perceus_ui__/kernel/runtime.ts",
        include_str!("../../../../packages/perceus-ui/src/kernel/runtime.ts"),
    ),
];

/// Classification of a module in the Perceus-UI program (`D18`, `Implementation §2.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModuleRole {
    /// `packages/perceus-ui/src/**` framework kernel, `nav.tsx`, `kit.tsx`, `test.ts`.
    Framework,
    /// `*.host.ts` / `*.host.js` optional JS port provider module.
    Host,
    /// External package module (`node_modules`, `.cjs`, `.mjs`, or legacy `*.plain.ts` / `*.plain.js`); ordinary app helpers should use regular `.ts` files under D18–D21.
    Ordinary,
    /// Application `.ts` / `.tsx` dialect module.
    App,
}

/// Built-in compiler intrinsics exported by `"perceus-ui"` (and `"perceus-ui/kit"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IntrinsicKind {
    // App & State
    DefineApp,
    Tx,
    Update,
    Local,
    Port,
    Command,
    Request,
    Stream,
    Buffer,
    Clone,
    Encode,
    Decode,
    Share,
    Pack,
    Cx,
    NextRandom,
    DefineTheme,
    // D19 Borrow-only array operations (`programming-model.md` §6.1)
    Some,
    Every,
    Includes,
    IndexOf,
    Find,
    FindIndex,
    Reduce,
    Count,
    Sum,
    Min,
    Max,
    Select,
    // Built-in host elements
    ElemView,
    ElemText,
    ElemImage,
    ElemTextInput,
    ElemScroll,
    ElemSprite,
    ElemSurface,
    // Built-in control-flow regions
    RegionShow,
    RegionSwitch,
    RegionMatch,
    RegionFor,
    RegionIndex,
    RegionVirtualList,
    RegionPortal,
    RegionDefer,
    RegionErrorBoundary,
    RegionFocusRegion,
}

impl IntrinsicKind {
    #[must_use]
    pub fn from_framework_export(logical_path: &str, name: &str) -> Option<Self> {
        if logical_path.ends_with("/kit.tsx") {
            return (name == "VirtualList").then_some(Self::RegionVirtualList);
        }
        if !logical_path.starts_with(EMBEDDED_PKG_PREFIX) {
            return None;
        }
        Some(match name {
            "defineApp" => Self::DefineApp,
            "tx" => Self::Tx,
            "update" => Self::Update,
            "local" => Self::Local,
            "port" => Self::Port,
            "command" => Self::Command,
            "request" => Self::Request,
            "stream" => Self::Stream,
            "buffer" => Self::Buffer,
            "clone" => Self::Clone,
            "encode" => Self::Encode,
            "decode" => Self::Decode,
            "share" => Self::Share,
            "pack" => Self::Pack,
            "cx" => Self::Cx,
            "nextRandom" => Self::NextRandom,
            "defineTheme" => Self::DefineTheme,
            "some" => Self::Some,
            "every" => Self::Every,
            "includes" => Self::Includes,
            "indexOf" => Self::IndexOf,
            "find" => Self::Find,
            "findIndex" => Self::FindIndex,
            "reduce" => Self::Reduce,
            "count" => Self::Count,
            "sum" => Self::Sum,
            "min" => Self::Min,
            "max" => Self::Max,
            "select" => Self::Select,
            "View" => Self::ElemView,
            "Text" => Self::ElemText,
            "Image" => Self::ElemImage,
            "TextInput" => Self::ElemTextInput,
            "Scroll" => Self::ElemScroll,
            "Sprite" => Self::ElemSprite,
            "Surface" => Self::ElemSurface,
            "Show" => Self::RegionShow,
            "Switch" => Self::RegionSwitch,
            "Match" => Self::RegionMatch,
            "For" => Self::RegionFor,
            "Index" => Self::RegionIndex,
            "VirtualList" => Self::RegionVirtualList,
            "Portal" => Self::RegionPortal,
            "Defer" => Self::RegionDefer,
            "ErrorBoundary" => Self::RegionErrorBoundary,
            "__pui_FocusRegion" => Self::RegionFocusRegion,
            _ => return None,
        })
    }

    /// Host node type integer (`protocol.md` §1: `0` view, `1` text, `2` image, `3` surface).
    #[must_use]
    pub const fn host_node_type(self) -> Option<i32> {
        Some(match self {
            Self::ElemView | Self::ElemTextInput | Self::ElemScroll => 0,
            Self::ElemText => 1,
            Self::ElemImage | Self::ElemSprite => 2,
            Self::ElemSurface => 3,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn is_borrow_array_fn(self) -> bool {
        matches!(
            self,
            Self::Some
                | Self::Every
                | Self::Includes
                | Self::IndexOf
                | Self::Find
                | Self::FindIndex
                | Self::Reduce
                | Self::Count
                | Self::Sum
                | Self::Min
                | Self::Max
                | Self::Select
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BufferElemKind {
    Float32,
    Float64,
    Int32,
    Uint32,
    Int16,
    Uint16,
    Int8,
    Uint8,
    Uint8Clamped,
}

impl BufferElemKind {
    #[must_use]
    pub fn from_ctor_name(name: &str) -> Option<Self> {
        Some(match name {
            "Float32Array" => Self::Float32,
            "Float64Array" => Self::Float64,
            "Int32Array" => Self::Int32,
            "Uint32Array" => Self::Uint32,
            "Int16Array" => Self::Int16,
            "Uint16Array" => Self::Uint16,
            "Int8Array" => Self::Int8,
            "Uint8Array" => Self::Uint8,
            "Uint8ClampedArray" => Self::Uint8Clamped,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn ctor_name(self) -> &'static str {
        match self {
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortMemberKind {
    Command,
    Request,
    Stream,
}

#[derive(Clone, Debug)]
pub(crate) struct PortMemberDecl {
    pub op_index: u16,
    pub name: String,
    pub kind: PortMemberKind,
    pub param_types: Vec<UiTypeExpr>,
    pub result_type: Option<UiTypeExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub(crate) struct LinkedPort {
    pub port_id: u16,
    pub module_id: ModuleId,
    pub binding_id: usize,
    pub local_name: String,
    pub mangled_name: String,
    pub capability: String,
    pub members: Vec<PortMemberDecl>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedBuffer {
    pub buffer_id: u16,
    pub module_id: ModuleId,
    pub binding_id: usize,
    pub local_name: String,
    pub mangled_name: String,
    pub elem_kind: BufferElemKind,
    pub length: usize,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub(crate) struct LinkedTx {
    pub tx_id: u16,
    pub stable_key: String,
    pub module_id: ModuleId,
    pub binding_id: usize,
    pub body_fn_id: FunctionId,
    pub local_name: String,
    pub mangled_name: String,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub(crate) struct LinkedHelper {
    pub helper_id: usize,
    pub module_id: ModuleId,
    pub binding_id: Option<usize>,
    pub fn_id: FunctionId,
    pub role: ModuleRole,
    pub local_name: String,
    pub mangled_name: String,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub(crate) struct LinkedComponent {
    pub comp_id: usize,
    pub module_id: ModuleId,
    pub binding_id: Option<usize>,
    pub fn_id: FunctionId,
    pub role: ModuleRole,
    pub local_name: String,
    pub mangled_name: String,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub(crate) struct LinkedConst {
    pub const_id: usize,
    pub module_id: ModuleId,
    pub binding_id: usize,
    pub is_const_decl: bool,
    pub local_name: String,
    pub mangled_name: String,
    pub init_ops: Option<Range<usize>>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedApp {
    pub module_id: ModuleId,
    pub init_sym: Option<ResolvedSymbol>,
    pub view_sym: Option<ResolvedSymbol>,
    pub subscriptions_sym: Option<ResolvedSymbol>,
    pub migrate_sym: Option<ResolvedSymbol>,
    pub on_error_sym: Option<ResolvedSymbol>,
    pub schema_override: Option<String>,
    pub queue_capacity: Option<usize>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResolvedSymbol {
    Intrinsic(IntrinsicKind),
    Tx(usize),
    Port(usize),
    Buffer(usize),
    Helper(usize),
    Component(usize),
    Const(usize),
    Enum(ModuleId, usize),
    Namespace(ModuleId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResolvedTypeRef {
    Interface(ModuleId, usize),
    TypeAlias(ModuleId, usize),
    Enum(ModuleId, usize),
    Namespace(ModuleId),
}

/// One parsed & resolved module in the linked Perceus-UI module graph.
pub(crate) struct LinkedModule {
    pub id: ModuleId,
    pub path: PathBuf,
    pub logical_path: String,
    pub role: ModuleRole,
    pub raw_source: String,
    pub(in crate::engine::compiler) tree: FunctionTree<'static>,
    /// Map from `IrModule::requested_modules` index -> target `ModuleId`.
    pub resolved_requests: Vec<Option<ModuleId>>,
    /// Map from local identifier name -> `ResolvedSymbol`.
    pub value_symbols: BTreeMap<String, ResolvedSymbol>,
    /// Map from exported value name -> `ResolvedSymbol`.
    pub value_exports: BTreeMap<String, ResolvedSymbol>,
    /// Map from `tree.functions[0].closure_variables` index -> canonical `(def_mod_id, def_binding_id)`!
    pub closure_to_canonical_binding: BTreeMap<u16, (ModuleId, usize)>,
    /// Map from exported value name -> canonical `(def_mod_id, def_binding_id)`!
    pub export_to_canonical_binding: BTreeMap<String, (ModuleId, usize)>,
    /// Map from `tree.functions[0].closure_variables` index -> `ResolvedSymbol`.
    pub closure_to_symbol: BTreeMap<u16, ResolvedSymbol>,
    /// Map from local type name -> `ResolvedTypeRef`.
    pub type_symbols: BTreeMap<String, ResolvedTypeRef>,
    /// Map from exported type name -> `ResolvedTypeRef`.
    pub type_exports: BTreeMap<String, ResolvedTypeRef>,
}

/// Metadata for an inline `update(target, (d) => { ... })` call promoted to a `LinkedTx`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InlineUpdateSite {
    pub tx_idx: usize,
    pub owner_fn: FunctionId,
    pub make_op_idx: usize,
    pub const_idx: u32,
    pub inline_fn: FunctionId,
}

/// Complete multi-module linked Perceus-UI program (`Implementation §2.3`).
pub(crate) struct LinkedProgram {
    pub entry_module: ModuleId,
    pub jsx_runtime_module: Option<ModuleId>,
    pub runtime_index_module: Option<ModuleId>,
    pub modules: Vec<LinkedModule>,
    /// Topological execution order of modules (`0..modules.len()`).
    pub topo_order: Vec<ModuleId>,
    pub has_theme_module: bool,
    pub app: Option<LinkedApp>,
    pub txs: Vec<LinkedTx>,
    /// Map `(module_id, caller_fn_id, call_cursor_op_idx) -> InlineUpdateSite` for inline `update(target, (d) => ...)` calls.
    pub inline_update_txs: BTreeMap<(ModuleId, FunctionId, usize), InlineUpdateSite>,
    pub ports: Vec<LinkedPort>,
    pub buffers: Vec<LinkedBuffer>,
    pub helpers: Vec<LinkedHelper>,
    pub components: Vec<LinkedComponent>,
    pub consts: Vec<LinkedConst>,
    pub reachable_helpers: BTreeSet<usize>,
    pub reachable_components: BTreeSet<usize>,
    pub reachable_txs: BTreeSet<usize>,
    /// Module-level mutable (`let` / `var`) binding names recorded so views reading them emit `PUI301` notes (`D20`).
    pub mutable_module_bindings: BTreeSet<(ModuleId, String)>,
    pub diagnostics: Vec<UiDiagnostic>,
}

impl LinkedProgram {
    #[must_use]
    pub fn span_of(&self, mod_id: ModuleId, span: Span) -> UiSpan {
        if let Some(m) = self.modules.get(mod_id) {
            UiSpan::from_bytes(
                &m.logical_path,
                &m.raw_source,
                span.start.byte_offset,
                span.end.byte_offset,
            )
        } else {
            UiSpan::point(
                "<unknown>",
                span.start.line.max(1),
                span.start.column.max(1),
            )
        }
    }

    #[must_use]
    pub fn span_at_offset(&self, mod_id: ModuleId, byte_offset: usize) -> UiSpan {
        if let Some(m) = self.modules.get(mod_id) {
            let end = (byte_offset + 1).min(m.raw_source.len());
            UiSpan::from_bytes(&m.logical_path, &m.raw_source, byte_offset, end)
        } else {
            UiSpan::point("<unknown>", 1, 1)
        }
    }

    /// Resolve a `ClosureVariable` index on ANY function `(mod_id, fn_id)` back to its
    /// top-level `ResolvedSymbol` (following `ParentClosure` relays up to `functions[0]`)!
    #[must_use]
    pub fn resolve_fn_closure_symbol(
        &self,
        mod_id: ModuleId,
        mut fn_id: FunctionId,
        mut cv_idx: u16,
    ) -> Option<ResolvedSymbol> {
        let m = self.modules.get(mod_id)?;
        while fn_id != 0 {
            let cv = m
                .tree
                .functions
                .get(fn_id)?
                .closure_variables
                .get(usize::from(cv_idx))?;
            match cv.source {
                ClosureSource::ParentClosure(parent_cv) => {
                    fn_id = m.tree.functions[fn_id].parent?.function;
                    cv_idx = parent_cv;
                }
                _ => return None,
            }
        }
        m.closure_to_symbol.get(&cv_idx).copied()
    }

    /// Resolve a `ClosureVariable` index on `(mod_id, fn_id)` to a global identifier name if it is a `Global`/`ParentGlobal`.
    #[must_use]
    pub fn resolve_fn_global_name(
        &self,
        mod_id: ModuleId,
        mut fn_id: FunctionId,
        mut cv_idx: u16,
    ) -> Option<String> {
        let m = self.modules.get(mod_id)?;
        loop {
            let func = m.tree.functions.get(fn_id)?;
            let cv = func.closure_variables.get(usize::from(cv_idx))?;
            match cv.source {
                ClosureSource::Global | ClosureSource::GlobalDeclaration => {
                    return closure_name_string(func, cv.name);
                }
                ClosureSource::ParentGlobal(parent_cv) => {
                    fn_id = func.parent?.function;
                    cv_idx = parent_cv;
                }
                _ => return None,
            }
        }
    }

    #[must_use]
    pub fn resolve_type_name(&self, mod_id: ModuleId, name: &str) -> Option<ResolvedTypeRef> {
        let m = self.modules.get(mod_id)?;
        if let Some((ns_name, member)) = name.split_once('.') {
            if let Some(ResolvedTypeRef::Namespace(ns_mod)) = m.type_symbols.get(ns_name) {
                return self.modules.get(*ns_mod)?.type_exports.get(member).copied();
            }
            if let Some(ResolvedSymbol::Namespace(ns_mod)) = m.value_symbols.get(ns_name) {
                return self.modules.get(*ns_mod)?.type_exports.get(member).copied();
            }
        }
        m.type_symbols.get(name).copied()
    }
}

pub(in crate::engine::compiler) fn closure_name_string(
    func: &crate::engine::compiler::model::ir::function::FunctionIr,
    cname: ClosureVariableName,
) -> Option<String> {
    let ClosureVariableName::Constant(c_idx) = cname else {
        return None;
    };
    match func.constants.get(c_idx as usize)? {
        IrConstant::Primitive(PrimitiveValue::String(s)) | IrConstant::AtomString(s) => {
            Some(s.to_utf8_lossy())
        }
        _ => None,
    }
}

pub(in crate::engine::compiler) fn ir_const_string(
    func: &crate::engine::compiler::model::ir::function::FunctionIr,
    c_idx: u32,
) -> Option<String> {
    match func.constants.get(c_idx as usize)? {
        IrConstant::Primitive(PrimitiveValue::String(s)) | IrConstant::AtomString(s) => {
            Some(s.to_utf8_lossy())
        }
        _ => None,
    }
}

/// Parse, resolve, and link the complete Perceus-UI module graph starting from `entry_path`.
pub(crate) fn link_module_graph(
    entry_path: &Path,
    packages_root: Option<&Path>,
    virtual_files: Option<&BTreeMap<PathBuf, String>>,
    strict_mode: bool,
) -> LinkedProgram {
    let mut loader = GraphBuilder {
        packages_root,
        virtual_files,
        strict_mode,
        path_to_id: BTreeMap::new(),
        modules: Vec::new(),
        visiting_stack: Vec::new(),
        topo_order: Vec::new(),
        diagnostics: Vec::new(),
    };

    let norm_entry = normalize_path(entry_path);
    let entry_id = loader.load_recursive(&norm_entry, None).unwrap_or(0);

    // Ensure embedded `perceus-ui/jsx-runtime` and `perceus-ui` root index are loaded so both
    // Reference Backend (`jsx`, `defineApp`) and Optimized Backend (`__pui_boot`, `__pui_*` slots/lists/ops)
    // can link directly against `packages/perceus-ui/src/**`!
    let jsx_rt_id = loader.load_recursive(Path::new("/__perceus_ui__/jsx-runtime.ts"), None);
    let rt_idx_id = loader.load_recursive(Path::new("/__perceus_ui__/index.ts"), None);

    let mut prog = LinkedProgram {
        entry_module: entry_id,
        jsx_runtime_module: jsx_rt_id,
        runtime_index_module: rt_idx_id,
        modules: loader.modules,
        topo_order: loader.topo_order,
        has_theme_module: false,
        app: None,
        txs: Vec::new(),
        inline_update_txs: BTreeMap::new(),
        ports: Vec::new(),
        buffers: Vec::new(),
        helpers: Vec::new(),
        components: Vec::new(),
        consts: Vec::new(),
        reachable_helpers: BTreeSet::new(),
        reachable_components: BTreeSet::new(),
        reachable_txs: BTreeSet::new(),
        mutable_module_bindings: BTreeSet::new(),
        diagnostics: loader.diagnostics,
    };

    if prog.modules.is_empty() {
        return prog;
    }

    // 1. Check `PUI720` (dynamic `import()`, `eval()`, `Function()`, `require()`) and `PUI701` (mutable module bindings in `App`)
    check_module_level_rules(&mut prog, strict_mode);

    // 2. Link cross-module type exports & imports (`UiModuleMeta`)
    link_type_environments(&mut prog);

    // 3. First pass: classify direct framework intrinsics, top-level functions/components/enums/consts,
    //    and propagate imports/exports to fixpoint so `tx(...)`, `port(...)`, `buffer(...)`, `defineApp(...)`,
    //    and `defineTheme(...)` calls recognize imported intrinsics across re-exports!
    classify_and_link_value_symbols(&mut prog, strict_mode);

    // 4. Check `PUI201` (`tx(...)` invoked inside non-root function or non-`const` binding)
    check_pui201_non_toplevel_tx(&mut prog, strict_mode);

    // 5. Compute reachable helpers, components, and transactions from `defineApp`
    compute_reachability(&mut prog);

    // 6. Check `PUI705` (exported or top-level `subscriptions` / `migrate` in App modules not wired into `defineApp`)
    check_unwired_app_lifecycle_exports(&mut prog, strict_mode);

    prog
}

struct GraphBuilder<'a> {
    packages_root: Option<&'a Path>,
    virtual_files: Option<&'a BTreeMap<PathBuf, String>>,
    strict_mode: bool,
    path_to_id: BTreeMap<PathBuf, ModuleId>,
    modules: Vec<LinkedModule>,
    visiting_stack: Vec<PathBuf>,
    topo_order: Vec<ModuleId>,
    diagnostics: Vec<UiDiagnostic>,
}

impl<'a> GraphBuilder<'a> {
    fn load_recursive(
        &mut self,
        target_path: &Path,
        requester: Option<(ModuleId, Span, &str)>,
    ) -> Option<ModuleId> {
        let norm = normalize_path(target_path);

        // Cyclic imports (`D21`, `diagnostics.md §PUI710`): allowed with standard ESM live-binding semantics!
        if self.visiting_stack.contains(&norm) {
            return self.path_to_id.get(&norm).copied();
        }

        if let Some(&existing) = self.path_to_id.get(&norm) {
            return Some(existing);
        }

        let (orig_source, role) = match self.read_module_source(&norm) {
            Ok(pair) => pair,
            Err(err_msg) => {
                let sp = if let Some((req_mod, req_span, _)) = requester {
                    let m = &self.modules[req_mod];
                    UiSpan::from_bytes(
                        &m.logical_path,
                        &m.raw_source,
                        req_span.start.byte_offset,
                        req_span.end.byte_offset,
                    )
                } else {
                    UiSpan::point(norm.to_string_lossy(), 1, 1)
                };
                let code = if requester.is_some() {
                    "PUI710"
                } else {
                    "SYNTAX"
                };
                self.diagnostics.push(UiDiagnostic::error(
                    code,
                    sp,
                    err_msg,
                    "Install the package or verify the relative import path.",
                ));
                return None;
            }
        };

        let logical_path = norm.to_string_lossy().into_owned();
        // `D21` CommonJS interop + literal `import("./spec")` static lowering
        let parse_source =
            if role == ModuleRole::Ordinary && looks_like_commonjs(&logical_path, &orig_source) {
                wrap_commonjs_as_esm(&orig_source)
            } else if role != ModuleRole::Framework {
                rewrite_static_literal_dynamic_imports(&orig_source)
            } else {
                orig_source.clone()
            };
        let raw_source = orig_source;

        let tree = match parse_and_resolve_ui_module_owned(&parse_source, &logical_path) {
            Ok(t) => t,
            Err(err) => {
                let sp = if let Some(err_span) = err.span() {
                    UiSpan::from_bytes(
                        &logical_path,
                        &raw_source,
                        err_span.start.byte_offset,
                        err_span.end.byte_offset,
                    )
                } else {
                    UiSpan::point(&logical_path, 1, 1)
                };
                let msg = err.message().to_owned();
                let diagnostic_code = if msg.contains("import(") || msg.contains("eval") {
                    "PUI720"
                } else {
                    "SYNTAX"
                };
                self.diagnostics.push(UiDiagnostic::error(
                    diagnostic_code,
                    sp,
                    format!("Parse error in `{logical_path}`: {msg}"),
                    "Fix the TypeScript/TSX syntax error.",
                ));
                return None;
            }
        };

        // Gather runtime module requests AND type-only import specifiers
        let value_specs: Vec<(String, Span)> = tree
            .module
            .as_ref()
            .map(|im| {
                im.requested_modules
                    .iter()
                    .map(|r| {
                        (
                            r.specifier.to_utf8_lossy(),
                            dummy_span_at_start(&raw_source, &r.specifier.to_utf8_lossy()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        let type_specs: Vec<(String, Span)> = tree
            .ui_meta
            .type_imports
            .iter()
            .map(|ti| (ti.specifier.clone(), ti.span))
            .chain(
                tree.ui_meta
                    .type_exports
                    .iter()
                    .filter_map(|te| te.specifier.as_ref().map(|s| (s.clone(), te.span))),
            )
            .collect();

        let mod_id = self.modules.len();
        self.path_to_id.insert(norm.clone(), mod_id);
        self.modules.push(LinkedModule {
            id: mod_id,
            path: norm.clone(),
            logical_path,
            role,
            raw_source,
            tree,
            resolved_requests: vec![None; value_specs.len()],
            value_symbols: BTreeMap::new(),
            value_exports: BTreeMap::new(),
            closure_to_canonical_binding: BTreeMap::new(),
            export_to_canonical_binding: BTreeMap::new(),
            closure_to_symbol: BTreeMap::new(),
            type_symbols: BTreeMap::new(),
            type_exports: BTreeMap::new(),
        });

        self.visiting_stack.push(norm.clone());

        for (req_idx, (spec, sp)) in value_specs.iter().enumerate() {
            if let Some(dep_path) = self.resolve_specifier(&norm, spec) {
                let dep_id = self.load_recursive(&dep_path, Some((mod_id, *sp, spec)));
                self.modules[mod_id].resolved_requests[req_idx] = dep_id;
            } else {
                let diag_sp = self.module_span(mod_id, *sp);
                self.diagnostics.push(UiDiagnostic::error(
                    "PUI710",
                    diag_sp,
                    format!("Cannot resolve imported module `{spec}`."),
                    "Install the package in `node_modules` or correct the relative path / `package.json` `exports`.",
                ));
            }
        }

        // Load type-only imported modules without participating in value-import cycle failures
        let saved_stack = core::mem::take(&mut self.visiting_stack);
        for (spec, sp) in &type_specs {
            if let Some(dep_path) = self.resolve_specifier(&norm, spec)
                && !self.path_to_id.contains_key(&normalize_path(&dep_path))
            {
                let _ = self.load_recursive(&dep_path, Some((mod_id, *sp, spec)));
            }
        }
        self.visiting_stack = saved_stack;
        self.visiting_stack.pop();

        self.topo_order.push(mod_id);
        Some(mod_id)
    }

    fn module_span(&self, mod_id: ModuleId, span: Span) -> UiSpan {
        let m = &self.modules[mod_id];
        UiSpan::from_bytes(
            &m.logical_path,
            &m.raw_source,
            span.start.byte_offset,
            span.end.byte_offset,
        )
    }

    fn resolve_specifier(&self, from_module: &Path, spec: &str) -> Option<PathBuf> {
        // 1. `"perceus-ui"` package family
        if let Some(embedded_target) = match spec {
            "perceus-ui" => Some("/__perceus_ui__/index.ts"),
            "perceus-ui/jsx-runtime" => Some("/__perceus_ui__/jsx-runtime.ts"),
            "perceus-ui/jsx-dev-runtime" => Some("/__perceus_ui__/jsx-dev-runtime.ts"),
            "perceus-ui/nav" => Some("/__perceus_ui__/nav.tsx"),
            "perceus-ui/kit" => Some("/__perceus_ui__/kit.tsx"),
            "perceus-ui/test" => Some("/__perceus_ui__/test.ts"),
            "perceus-ui/kernel" => Some("/__perceus_ui__/kernel/index.ts"),
            _ => None,
        } {
            return Some(PathBuf::from(embedded_target));
        }

        // 2. Relative imports (`./foo`, `../bar`)
        if spec.starts_with("./") || spec.starts_with("../") {
            let parent = from_module.parent().unwrap_or_else(|| Path::new("/"));
            return self.probe_module_file(&parent.join(spec));
        }

        // 3. Bare package specifier (`pkg`, `pkg/sub`, `@scope/pkg`, `@scope/pkg/sub`)
        let (pkg_name, subpath) = split_bare_package_specifier(spec);
        if let Some(pkg_root) = self.packages_root
            && let Some(resolved) = self.resolve_in_package_dir(&pkg_root.join(pkg_name), &subpath)
        {
            return Some(resolved);
        }
        let mut dir_opt = from_module.parent();
        while let Some(dir) = dir_opt {
            let pkg_dir = dir.join("node_modules").join(pkg_name);
            if let Some(resolved) = self.resolve_in_package_dir(&pkg_dir, &subpath) {
                return Some(resolved);
            }
            dir_opt = dir.parent();
        }
        None
    }

    fn probe_module_file(&self, base: &Path) -> Option<PathBuf> {
        let joined = normalize_path(base);
        if self.module_file_exists(&joined) {
            return Some(joined);
        }
        for ext in [
            ".ts",
            ".tsx",
            ".plain.ts",
            ".plain.js",
            ".host.ts",
            ".mjs",
            ".js",
            ".cjs",
            "/index.ts",
            "/index.tsx",
            "/index.mjs",
            "/index.js",
            "/index.cjs",
        ] {
            let cand = PathBuf::from(format!("{}{ext}", joined.to_string_lossy()));
            let norm_cand = normalize_path(&cand);
            if self.module_file_exists(&norm_cand) {
                return Some(norm_cand);
            }
        }
        None
    }

    fn read_text_file(&self, path: &Path) -> Option<String> {
        let norm = normalize_path(path);
        if let Some(vf) = self.virtual_files
            && let Some(content) = vf.get(&norm)
        {
            return Some(content.clone());
        }
        std::fs::read_to_string(&norm).ok()
    }

    fn resolve_in_package_dir(&self, pkg_dir: &Path, subpath: &str) -> Option<PathBuf> {
        let pkg_json_path = normalize_path(&pkg_dir.join("package.json"));
        if let Some(pkg_json) = self.read_text_file(&pkg_json_path) {
            // 1. `exports` field takes precedence and is strictly enforced (`diagnostics.md §PUI710`)
            if let Some(exports_val) = extract_pkg_json_field(&pkg_json, "exports") {
                if let Some(target) = resolve_pkg_exports(&exports_val, subpath) {
                    return self.probe_module_file(&pkg_dir.join(target));
                }
                // `exports` exists and did not match `subpath` -> refuse fallback!
                return None;
            }
            // 2. Root import fallback: `module` -> `main`
            if subpath == "." {
                for field in ["module", "main"] {
                    if let Some(val) = extract_pkg_json_string(&pkg_json, field)
                        && let Some(found) = self.probe_module_file(&pkg_dir.join(val))
                    {
                        return Some(found);
                    }
                }
            }
        }
        // 3. Direct file/subpath probe (or `src/index.ts` for workspace packages)
        if subpath == "." {
            for suffix in [
                "src/index.ts",
                "index.mjs",
                "index.js",
                "index.cjs",
                "index.ts",
            ] {
                let cand = normalize_path(&pkg_dir.join(suffix));
                if self.module_file_exists(&cand) {
                    return Some(cand);
                }
            }
            None
        } else {
            let rel = subpath.trim_start_matches("./");
            self.probe_module_file(&pkg_dir.join(rel))
        }
    }

    fn module_file_exists(&self, norm_path: &Path) -> bool {
        let s = norm_path.to_string_lossy();
        if s.starts_with(EMBEDDED_PKG_PREFIX) {
            if let Some(pkg_root) = self.packages_root {
                let rel = s.trim_start_matches("/__perceus_ui__/");
                if pkg_root.join("perceus-ui/src").join(rel).is_file() {
                    return true;
                }
            }
            return EMBEDDED_PERCEUS_UI_FILES.iter().any(|(k, _)| *k == s);
        }
        if let Some(vf) = self.virtual_files
            && vf.contains_key(norm_path)
        {
            return true;
        }
        norm_path.is_file()
    }

    fn read_module_source(&self, norm_path: &Path) -> Result<(String, ModuleRole), String> {
        let s = norm_path.to_string_lossy();
        if s.starts_with(EMBEDDED_PKG_PREFIX) {
            if let Some(pkg_root) = self.packages_root {
                let rel = s.trim_start_matches("/__perceus_ui__/");
                let disk_path = pkg_root.join("perceus-ui/src").join(rel);
                if let Ok(disk_src) = std::fs::read_to_string(&disk_path) {
                    return Ok((disk_src, ModuleRole::Framework));
                }
            }
            if let Some((_, src)) = EMBEDDED_PERCEUS_UI_FILES.iter().find(|(k, _)| *k == s) {
                return Ok(((*src).to_owned(), ModuleRole::Framework));
            }
            return Err(format!("Embedded perceus-ui module `{s}` not found."));
        }

        let role = classify_path_role(&s, self.packages_root);
        if let Some(vf) = self.virtual_files
            && let Some(content) = vf.get(norm_path)
        {
            return Ok((content.clone(), role));
        }
        let content =
            std::fs::read_to_string(norm_path).map_err(|e| format!("Failed to read `{s}`: {e}"))?;
        Ok((content, role))
    }
}

fn classify_path_role(path_str: &str, packages_root: Option<&Path>) -> ModuleRole {
    if path_str.starts_with(EMBEDDED_PKG_PREFIX) {
        return ModuleRole::Framework;
    }
    if let Some(pr) = packages_root {
        let pr_str = normalize_path(pr).to_string_lossy().into_owned();
        if path_str.starts_with(&format!("{pr_str}/perceus-ui/")) {
            return ModuleRole::Framework;
        }
    }
    if path_str.contains("/packages/perceus-ui/src/") {
        return ModuleRole::Framework;
    }
    if path_str.ends_with(".host.ts") || path_str.ends_with(".host.js") {
        return ModuleRole::Host;
    }
    if path_str.ends_with(".plain.ts")
        || path_str.ends_with(".plain.js")
        || path_str.ends_with(".plain.tsx")
        || path_str.ends_with(".cjs")
        || path_str.ends_with(".mjs")
        || path_str.contains("/node_modules/")
    {
        return ModuleRole::Ordinary;
    }
    ModuleRole::App
}

#[must_use]
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn dummy_span_at_start(source: &str, needle: &str) -> Span {
    if let Some(idx) = source.find(needle) {
        let mut line = 1u32;
        let mut col = 1u32;
        for ch in source[..idx].chars() {
            if ch == '\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        let start = Position {
            byte_offset: idx,
            line,
            column: col,
        };
        let end = Position {
            byte_offset: idx + needle.len(),
            line,
            column: col + needle.len() as u32,
        };
        Span::new(start, end)
    } else {
        let p = Position {
            byte_offset: 0,
            line: 1,
            column: 1,
        };
        Span::new(p, p)
    }
}

// ============================================================================
// Module-Level Rules: `PUI720` (Dynamic Import/Eval) & `PUI701` (Mutable Top-Level)
// ============================================================================

fn check_module_level_rules(prog: &mut LinkedProgram, strict_mode: bool) {
    let mod_count = prog.modules.len();
    for mod_id in 0..mod_count {
        let role = prog.modules[mod_id].role;
        if role == ModuleRole::Framework {
            continue;
        }

        // 1. `PUI720` (error): non-literal dynamic `import(expr)`.
        //    `PUI730` (note): `eval`, `Function` constructor, or free globals not provided by the device.
        let fn_count = prog.modules[mod_id].tree.functions.len();
        let mut noted_globals: BTreeSet<String> = BTreeSet::new();
        for fn_id in 0..fn_count {
            let mut pui720_offsets: Vec<(usize, &'static str)> = Vec::new();
            let mut pui730_entries: Vec<(usize, String)> = Vec::new();
            {
                let func = &prog.modules[mod_id].tree.functions[fn_id];
                for (op_idx, sop) in func.ops.iter().enumerate() {
                    let off = sop
                        .pc_site
                        .map_or(func.source.span.start.byte_offset, |s| s.as_usize());
                    match &sop.op {
                        IrOp::Bytecode(Instruction::Import) => {
                            pui720_offsets
                                .push((off, "Dynamic `import()` with a non-literal specifier"));
                        }
                        IrOp::EvalCall { .. } => {
                            if noted_globals.insert("eval".to_owned()) {
                                pui730_entries.push((off, "eval".to_owned()));
                            }
                        }
                        IrOp::Bytecode(Instruction::GetVar(cv) | Instruction::GetVarUndef(cv)) => {
                            if let Some(gname) = prog.resolve_fn_global_name(mod_id, fn_id, *cv) {
                                let is_func_ctor = gname == "Function"
                                    && func.ops.get(op_idx + 1).is_some_and(|next| {
                                        matches!(
                                            next.op,
                                            IrOp::Bytecode(
                                                Instruction::Call(_)
                                                    | Instruction::Construct(_)
                                                    | Instruction::Dup
                                            )
                                        )
                                    });
                                if (gname == "eval"
                                    || is_func_ctor
                                    || !is_device_provided_global(&gname))
                                    && noted_globals.insert(gname.clone())
                                {
                                    pui730_entries.push((off, gname));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            for (off, label) in pui720_offsets {
                let sp = prog.span_at_offset(mod_id, off);
                prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI720",
                    strict_mode,
                    sp,
                    format!("{label} cannot be compiled into a single precompiled image."),
                    "Import each module statically or use `import(\"./literal\")` with a string literal specifier.",
                ));
            }
            for (off, gname) in pui730_entries {
                let sp = prog.span_at_offset(mod_id, off);
                let msg = if gname == "eval" || gname == "Function" {
                    format!(
                        "`{gname}` is not available on devices without an on-device compiler and will throw if reached."
                    )
                } else {
                    format!(
                        "Global `{gname}` is not provided by the engine, kernel, or default device profile and will fail if reached."
                    )
                };
                prog.diagnostics.push(UiDiagnostic::note(
                    "PUI730",
                    sp,
                    msg,
                    "Use a package that does not require this global, or run on a target host that provides it.",
                ));
            }
        }

        // 2. Record module-level mutable (`let` / `var`) bindings so views reading them emit
        //    a `PUI301` note (`D20`: `PUI701` and module-level `class` bans are withdrawn).
        if role == ModuleRole::App {
            let mut mutables: Vec<String> = Vec::new();
            if let Some(im) = prog.modules[mod_id].tree.module.as_ref() {
                for b in &im.bindings {
                    if b.import.is_some() || b.is_import_meta {
                        continue;
                    }
                    let bname = prog.modules[mod_id].tree.names.name(b.name);
                    if bname == crate::engine::code::module::MODULE_DEFAULT_BINDING_NAME
                        || bname.starts_with('<')
                    {
                        continue;
                    }
                    if matches!(
                        b.declaration,
                        Some(ModuleDeclarationOrigin::Var)
                            | Some(ModuleDeclarationOrigin::Lexical { is_const: false })
                    ) {
                        mutables.push(bname.to_owned());
                    }
                }
            }
            for bname in mutables {
                prog.mutable_module_bindings.insert((mod_id, bname));
            }
        }
    }
}

fn find_decl_offset(source: &str, ident: &str) -> usize {
    for pat in [
        format!("let {ident}"),
        format!("var {ident}"),
        format!("const {ident}"),
        ident.to_owned(),
    ] {
        if let Some(pos) = source.find(&pat) {
            return pos;
        }
    }
    0
}

// ============================================================================
// Cross-Module Type Environment Linking (`UiModuleMeta`)
// ============================================================================

fn link_type_environments(prog: &mut LinkedProgram) {
    // 1. Seed local type declarations & direct type exports on every module
    for mod_id in 0..prog.modules.len() {
        let mut local_types = BTreeMap::new();
        let mut exported_types = BTreeMap::new();
        {
            let meta = &prog.modules[mod_id].tree.ui_meta;
            for (idx, iface) in meta.interfaces.iter().enumerate() {
                let r = ResolvedTypeRef::Interface(mod_id, idx);
                local_types.insert(iface.name.clone(), r);
                if iface.exported {
                    exported_types.insert(iface.name.clone(), r);
                }
            }
            for (idx, alias) in meta.type_aliases.iter().enumerate() {
                let r = ResolvedTypeRef::TypeAlias(mod_id, idx);
                local_types.insert(alias.name.clone(), r);
                if alias.exported {
                    exported_types.insert(alias.name.clone(), r);
                }
            }
            for (idx, en) in meta.enums.iter().enumerate() {
                let r = ResolvedTypeRef::Enum(mod_id, idx);
                local_types.insert(en.name.clone(), r);
                if en.exported {
                    exported_types.insert(en.name.clone(), r);
                }
            }
        }
        prog.modules[mod_id].type_symbols = local_types;
        prog.modules[mod_id].type_exports = exported_types;
    }

    // 2. Propagate `import type`, inline `import { type X }`, `export type { ... }`, `export *` to fixpoint
    for _ in 0..prog.modules.len() + 2 {
        let mut changed = false;
        for mod_id in 0..prog.modules.len() {
            let mod_path = prog.modules[mod_id].path.clone();
            let type_imports = prog.modules[mod_id].tree.ui_meta.type_imports.clone();
            let type_exports = prog.modules[mod_id].tree.ui_meta.type_exports.clone();

            // Also include regular ES `import { Foo } from "./m"` when `Foo` is a type in `./m`!
            let value_import_pairs: Vec<(Option<ModuleId>, String, String, bool)> = prog.modules
                [mod_id]
                .tree
                .module
                .as_ref()
                .map(|im| {
                    im.imports
                        .iter()
                        .map(|imp| {
                            let target_mod = prog.modules[mod_id]
                                .resolved_requests
                                .get(imp.request.0 as usize)
                                .copied()
                                .flatten();
                            let local_name = prog.modules[mod_id]
                                .tree
                                .names
                                .name(im.bindings[imp.binding.0].name)
                                .to_owned();
                            match &imp.import_name {
                                ModuleImportName::Name(n) => {
                                    (target_mod, n.to_utf8_lossy(), local_name, false)
                                }
                                ModuleImportName::Namespace => {
                                    (target_mod, "*".to_owned(), local_name, true)
                                }
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            let star_export_targets: Vec<ModuleId> = prog.modules[mod_id]
                .tree
                .module
                .as_ref()
                .map(|im| {
                    im.star_exports
                        .iter()
                        .filter_map(|se| {
                            prog.modules[mod_id]
                                .resolved_requests
                                .get(se.request.0 as usize)
                                .copied()
                                .flatten()
                        })
                        .collect()
                })
                .unwrap_or_default();

            for ti in &type_imports {
                if let Some(target_mod) = find_loaded_module_by_spec(prog, &mod_path, &ti.specifier)
                {
                    let resolved = if ti.is_namespace {
                        Some(ResolvedTypeRef::Namespace(target_mod))
                    } else {
                        prog.modules[target_mod]
                            .type_exports
                            .get(&ti.imported)
                            .copied()
                    };
                    if let Some(r) = resolved
                        && prog.modules[mod_id]
                            .type_symbols
                            .insert(ti.local.clone(), r)
                            != Some(r)
                    {
                        changed = true;
                    }
                }
            }

            for (target_opt, imported, local, is_ns) in value_import_pairs {
                if let Some(target_mod) = target_opt {
                    let resolved = if is_ns {
                        Some(ResolvedTypeRef::Namespace(target_mod))
                    } else {
                        prog.modules[target_mod]
                            .type_exports
                            .get(&imported)
                            .copied()
                    };
                    if let Some(r) = resolved
                        && prog.modules[mod_id].type_symbols.insert(local, r) != Some(r)
                    {
                        changed = true;
                    }
                }
            }

            for te in &type_exports {
                if let Some(spec) = &te.specifier {
                    if let Some(target_mod) = find_loaded_module_by_spec(prog, &mod_path, spec) {
                        if te.is_star {
                            let entries: Vec<(String, ResolvedTypeRef)> = prog.modules[target_mod]
                                .type_exports
                                .iter()
                                .map(|(k, v)| (k.clone(), *v))
                                .collect();
                            for (k, v) in entries {
                                if prog.modules[mod_id].type_exports.insert(k, v) != Some(v) {
                                    changed = true;
                                }
                            }
                        } else if let Some(&r) =
                            prog.modules[target_mod].type_exports.get(&te.local)
                            && prog.modules[mod_id]
                                .type_exports
                                .insert(te.exported.clone(), r)
                                != Some(r)
                        {
                            changed = true;
                        }
                    }
                } else if let Some(&r) = prog.modules[mod_id].type_symbols.get(&te.local)
                    && prog.modules[mod_id]
                        .type_exports
                        .insert(te.exported.clone(), r)
                        != Some(r)
                {
                    changed = true;
                }
            }

            for target_mod in star_export_targets {
                let entries: Vec<(String, ResolvedTypeRef)> = prog.modules[target_mod]
                    .type_exports
                    .iter()
                    .map(|(k, v)| (k.clone(), *v))
                    .collect();
                for (k, v) in entries {
                    if prog.modules[mod_id].type_exports.insert(k, v) != Some(v) {
                        changed = true;
                    }
                }
            }

            // Also propagate `export { Foo }` when `Foo` is a type in `type_symbols`!
            let local_reexports: Vec<(String, String)> = prog.modules[mod_id]
                .tree
                .module
                .as_ref()
                .map(|im| {
                    im.local_exports
                        .iter()
                        .map(|le| {
                            (
                                prog.modules[mod_id]
                                    .tree
                                    .names
                                    .name(le.local_name)
                                    .to_owned(),
                                le.export_name.to_utf8_lossy(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            for (local, exported) in local_reexports {
                if let Some(&r) = prog.modules[mod_id].type_symbols.get(&local)
                    && prog.modules[mod_id].type_exports.insert(exported, r) != Some(r)
                {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

fn find_loaded_module_by_spec(
    prog: &LinkedProgram,
    from_module: &Path,
    spec: &str,
) -> Option<ModuleId> {
    if let Some(embedded) = match spec {
        "perceus-ui" => Some("/__perceus_ui__/index.ts"),
        "perceus-ui/jsx-runtime" => Some("/__perceus_ui__/jsx-runtime.ts"),
        "perceus-ui/jsx-dev-runtime" => Some("/__perceus_ui__/jsx-dev-runtime.ts"),
        "perceus-ui/nav" => Some("/__perceus_ui__/nav.tsx"),
        "perceus-ui/kit" => Some("/__perceus_ui__/kit.tsx"),
        "perceus-ui/test" => Some("/__perceus_ui__/test.ts"),
        "perceus-ui/kernel" => Some("/__perceus_ui__/kernel/index.ts"),
        _ => None,
    } {
        return prog.modules.iter().position(|m| m.logical_path == embedded);
    }
    if spec.starts_with("./") || spec.starts_with("../") {
        let parent = from_module.parent().unwrap_or_else(|| Path::new("/"));
        let joined = normalize_path(&parent.join(spec));
        for ext in [
            "",
            ".ts",
            ".tsx",
            ".plain.ts",
            ".plain.js",
            ".host.ts",
            ".js",
            "/index.ts",
            "/index.tsx",
        ] {
            let cand = normalize_path(&PathBuf::from(format!("{}{ext}", joined.to_string_lossy())));
            if let Some(id) = prog.modules.iter().position(|m| m.path == cand) {
                return Some(id);
            }
        }
    }
    None
}

// ============================================================================
// Value Symbol Linking, Canonical Binding Resolution & Declaration Extraction
// ============================================================================

fn classify_and_link_value_symbols(prog: &mut LinkedProgram, strict_mode: bool) {
    // Step A: Build canonical `(def_mod_id, def_binding_id)` map for every module binding & export
    // First record each module's own non-import declarations: `export_table[mod_id][export_name] = (def_mod, def_bid)`
    let mut export_canonical: Vec<BTreeMap<String, (ModuleId, usize)>> =
        vec![BTreeMap::new(); prog.modules.len()];
    let mut binding_canonical: Vec<Vec<Option<(ModuleId, usize)>>> = prog
        .modules
        .iter()
        .map(|m| {
            let len = m.tree.module.as_ref().map_or(0, |im| im.bindings.len());
            vec![None; len]
        })
        .collect();

    for mod_id in 0..prog.modules.len() {
        if let Some(im) = prog.modules[mod_id].tree.module.as_ref() {
            for (bid, b) in im.bindings.iter().enumerate() {
                if b.import.is_none() && b.declaration.is_some() {
                    binding_canonical[mod_id][bid] = Some((mod_id, bid));
                }
            }
            for le in &im.local_exports {
                let Some(ModuleBindingId(bid)) = le.binding else {
                    continue;
                };
                if let Some(canon) = binding_canonical[mod_id][bid] {
                    export_canonical[mod_id].insert(le.export_name.to_utf8_lossy(), canon);
                }
            }
        }
    }

    // Propagate imports, indirect exports, and star exports to fixpoint
    for _ in 0..prog.modules.len() + 3 {
        let mut changed = false;
        for mod_id in 0..prog.modules.len() {
            let Some(im) = prog.modules[mod_id].tree.module.as_ref() else {
                continue;
            };
            let imports: Vec<(usize, Option<ModuleId>, Option<String>)> = im
                .imports
                .iter()
                .map(|imp| {
                    let tmod = prog.modules[mod_id]
                        .resolved_requests
                        .get(imp.request.0 as usize)
                        .copied()
                        .flatten();
                    let name = match &imp.import_name {
                        ModuleImportName::Name(n) => Some(n.to_utf8_lossy()),
                        ModuleImportName::Namespace => None,
                    };
                    (imp.binding.0, tmod, name)
                })
                .collect();
            let local_exports: Vec<(Option<usize>, String)> = im
                .local_exports
                .iter()
                .map(|le| (le.binding.map(|b| b.0), le.export_name.to_utf8_lossy()))
                .collect();
            let indirect_exports: Vec<(String, ModuleExportTarget)> = im
                .exports
                .iter()
                .map(|e| (e.export_name.to_utf8_lossy(), e.target.clone()))
                .collect();
            let star_targets: Vec<ModuleId> = im
                .star_exports
                .iter()
                .filter_map(|se| {
                    prog.modules[mod_id]
                        .resolved_requests
                        .get(se.request.0 as usize)
                        .copied()
                        .flatten()
                })
                .collect();

            for (bid, tmod_opt, iname_opt) in imports {
                if let (Some(tmod), Some(iname)) = (tmod_opt, iname_opt)
                    && let Some(&canon) = export_canonical[tmod].get(&iname)
                    && binding_canonical[mod_id][bid] != Some(canon)
                {
                    binding_canonical[mod_id][bid] = Some(canon);
                    changed = true;
                }
            }
            for (bid_opt, ename) in local_exports {
                if let Some(bid) = bid_opt
                    && let Some(canon) = binding_canonical[mod_id][bid]
                    && export_canonical[mod_id].insert(ename, canon) != Some(canon)
                {
                    changed = true;
                }
            }
            for (ename, target) in indirect_exports {
                match target {
                    ModuleExportTarget::Local { closure_index: cv } => {
                        // Find binding with `closure_index == Some(cv)`
                        if let Some(im2) = prog.modules[mod_id].tree.module.as_ref()
                            && let Some(bid) = im2
                                .bindings
                                .iter()
                                .position(|b| b.closure_index == Some(cv))
                            && let Some(canon) = binding_canonical[mod_id][bid]
                            && export_canonical[mod_id].insert(ename, canon) != Some(canon)
                        {
                            changed = true;
                        }
                    }
                    ModuleExportTarget::Indirect {
                        request: req_idx,
                        import_name,
                    } => {
                        if let Some(Some(tmod)) = prog.modules[mod_id]
                            .resolved_requests
                            .get(req_idx.0 as usize)
                            && let ModuleImportName::Name(n) = import_name
                        {
                            let ns = n.to_utf8_lossy();
                            if let Some(&canon) = export_canonical[*tmod].get(&ns)
                                && export_canonical[mod_id].insert(ename, canon) != Some(canon)
                            {
                                changed = true;
                            }
                        }
                    }
                }
            }
            for tmod in star_targets {
                let entries: Vec<(String, (ModuleId, usize))> = export_canonical[tmod]
                    .iter()
                    .filter(|(k, _)| k.as_str() != "default")
                    .map(|(k, v)| (k.clone(), *v))
                    .collect();
                for (k, v) in entries {
                    if let std::collections::btree_map::Entry::Vacant(e) =
                        export_canonical[mod_id].entry(k)
                    {
                        e.insert(v);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Store `closure_to_canonical_binding` and `export_to_canonical_binding` on every module
    for mod_id in 0..prog.modules.len() {
        let m = &mut prog.modules[mod_id];
        m.export_to_canonical_binding = export_canonical[mod_id].clone();
        if let Some(im) = m.tree.module.as_ref() {
            for (bid, b) in im.bindings.iter().enumerate() {
                if let (Some(cv), Some(canon)) = (b.closure_index, binding_canonical[mod_id][bid]) {
                    m.closure_to_canonical_binding.insert(cv, canon);
                }
            }
        }
    }

    // Step B: Classify every canonical defining binding `(def_mod, def_bid)` in topological order!
    let mut canonical_symbol: BTreeMap<(ModuleId, usize), ResolvedSymbol> = BTreeMap::new();
    let topo = prog.topo_order.clone();

    for &mod_id in &topo {
        let role = prog.modules[mod_id].role;
        let logical_path = prog.modules[mod_id].logical_path.clone();

        // Populate `closure_to_symbol` for already-classified imported canonical bindings in `mod_id`!
        let c_to_canon: Vec<(u16, (ModuleId, usize))> = prog.modules[mod_id]
            .closure_to_canonical_binding
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        for (cv, canon) in c_to_canon {
            if let Some(&sym) = canonical_symbol.get(&canon) {
                prog.modules[mod_id].closure_to_symbol.insert(cv, sym);
            }
        }

        // Map top-level `InitializeVarRef(cv)` / `PutVarRef(cv)` initializer op slices in `functions[0]`
        let init_slices = collect_top_level_initializer_slices(&prog.modules[mod_id].tree);

        // Classify enums first
        for idx in 0..prog.modules[mod_id].tree.ui_meta.enums.len() {
            let ename = prog.modules[mod_id].tree.ui_meta.enums[idx].name.clone();
            let sym = ResolvedSymbol::Enum(mod_id, idx);
            prog.modules[mod_id]
                .value_symbols
                .insert(ename.clone(), sym);
            if prog.modules[mod_id].tree.ui_meta.enums[idx].exported {
                prog.modules[mod_id]
                    .value_exports
                    .insert(ename.clone(), sym);
            }
            if let Some(im) = prog.modules[mod_id].tree.module.as_ref()
                && let Some((bid, b)) = im
                    .bindings
                    .iter()
                    .enumerate()
                    .find(|(_, b)| prog.modules[mod_id].tree.names.name(b.name) == ename)
            {
                canonical_symbol.insert((mod_id, bid), sym);
                if let Some(cv) = b.closure_index {
                    prog.modules[mod_id].closure_to_symbol.insert(cv, sym);
                }
            }
        }

        let num_bindings = prog.modules[mod_id]
            .tree
            .module
            .as_ref()
            .map_or(0, |im| im.bindings.len());

        for bid in 0..num_bindings {
            let (bname, decl_opt, import_opt, cv_opt) = {
                let im = prog.modules[mod_id].tree.module.as_ref().unwrap();
                let b = &im.bindings[bid];
                (
                    prog.modules[mod_id].tree.names.name(b.name).to_owned(),
                    b.declaration,
                    b.import,
                    b.closure_index,
                )
            };
            if import_opt.is_some() {
                // Namespace import `import * as NS from "./m"`?
                if let Some(im) = prog.modules[mod_id].tree.module.as_ref()
                    && let Some(imp) = im.imports.iter().find(|i| i.binding.0 == bid)
                    && matches!(imp.import_name, ModuleImportName::Namespace)
                    && let Some(Some(tmod)) = prog.modules[mod_id]
                        .resolved_requests
                        .get(imp.request.0 as usize)
                {
                    let sym = ResolvedSymbol::Namespace(*tmod);
                    prog.modules[mod_id].value_symbols.insert(bname, sym);
                    if let Some(cv) = cv_opt {
                        prog.modules[mod_id].closure_to_symbol.insert(cv, sym);
                    }
                } else if let Some(cv) = cv_opt
                    && let Some(&sym) = prog.modules[mod_id].closure_to_symbol.get(&cv)
                {
                    prog.modules[mod_id].value_symbols.insert(bname, sym);
                }
                continue;
            }
            let Some(decl) = decl_opt else {
                continue;
            };
            if canonical_symbol.contains_key(&(mod_id, bid)) {
                continue;
            }

            // 1. Defining framework intrinsic? (`packages/perceus-ui/src/**`, except `VirtualList` in `kit.tsx` which is BOTH a real `.tsx` component AND `RegionVirtualList`?
            // Wait: `VirtualList` in `packages/perceus-ui/src/kit.tsx` IS written in `.tsx` dialect (`D15`)!
            // Keeping `VirtualList` as `ResolvedSymbol::Component` means it compiles cleanly as a real `.tsx` component in BOTH Reference and Optimized!)
            if role == ModuleRole::Framework
                && !logical_path.ends_with("/kit.tsx")
                && !logical_path.ends_with("/nav.tsx")
                && let Some(ik) = IntrinsicKind::from_framework_export(&logical_path, &bname)
            {
                let sym = ResolvedSymbol::Intrinsic(ik);
                canonical_symbol.insert((mod_id, bid), sym);
                prog.modules[mod_id].value_symbols.insert(bname, sym);
                if let Some(cv) = cv_opt {
                    prog.modules[mod_id].closure_to_symbol.insert(cv, sym);
                }
                continue;
            }

            // 2. Top-level `function Foo(...) {}` declaration
            if let ModuleDeclarationOrigin::Function { constant, .. } = decl {
                let child_fn_id = match prog.modules[mod_id].tree.functions[0]
                    .constants
                    .get(constant as usize)
                {
                    Some(IrConstant::Child(fid)) => *fid,
                    _ => continue,
                };
                let fn_span = prog.modules[mod_id].tree.functions[child_fn_id].source.span;
                let is_comp =
                    function_is_jsx_component(&prog.modules[mod_id].tree, child_fn_id, &bname);
                let mangled = mangle_symbol_name(mod_id, &bname);
                let sym = if is_comp {
                    let cid = prog.components.len();
                    prog.components.push(LinkedComponent {
                        comp_id: cid,
                        module_id: mod_id,
                        binding_id: Some(bid),
                        fn_id: child_fn_id,
                        role,
                        local_name: bname.clone(),
                        mangled_name: mangled,
                        span: fn_span,
                    });
                    ResolvedSymbol::Component(cid)
                } else {
                    let hid = prog.helpers.len();
                    prog.helpers.push(LinkedHelper {
                        helper_id: hid,
                        module_id: mod_id,
                        binding_id: Some(bid),
                        fn_id: child_fn_id,
                        role,
                        local_name: bname.clone(),
                        mangled_name: mangled,
                        span: fn_span,
                    });
                    ResolvedSymbol::Helper(hid)
                };
                canonical_symbol.insert((mod_id, bid), sym);
                prog.modules[mod_id].value_symbols.insert(bname, sym);
                if let Some(cv) = cv_opt {
                    prog.modules[mod_id].closure_to_symbol.insert(cv, sym);
                }
                continue;
            }

            // 3. Top-level `const x = <init>;` / `let` / `var`
            let init_range = cv_opt.and_then(|cv| init_slices.get(&cv).cloned());
            let is_const_decl = matches!(decl, ModuleDeclarationOrigin::Lexical { is_const: true });
            let sym = classify_top_level_initializer(
                prog,
                mod_id,
                bid,
                &bname,
                role,
                is_const_decl,
                init_range,
                strict_mode,
            );
            canonical_symbol.insert((mod_id, bid), sym);
            prog.modules[mod_id].value_symbols.insert(bname, sym);
            if let Some(cv) = cv_opt {
                prog.modules[mod_id].closure_to_symbol.insert(cv, sym);
            }
        }

        // Populate `value_exports` for `mod_id` from `export_canonical[mod_id]`
        let exp_entries: Vec<(String, (ModuleId, usize))> = export_canonical[mod_id]
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (ename, canon) in exp_entries {
            if let Some(&sym) = canonical_symbol.get(&canon) {
                prog.modules[mod_id].value_exports.insert(ename, sym);
            }
        }

        // Also scan standalone top-level expression statements (`defineApp({...});` or `defineTheme({...});`)
        inspect_standalone_top_level_calls(prog, mod_id, strict_mode);
    }

    // Final sync of `closure_to_symbol` and `value_symbols` across all modules
    for mod_id in 0..prog.modules.len() {
        let pairs: Vec<(u16, (ModuleId, usize))> = prog.modules[mod_id]
            .closure_to_canonical_binding
            .iter()
            .map(|(&cv, &c)| (cv, c))
            .collect();
        for (cv, canon) in pairs {
            if let Some(&sym) = canonical_symbol.get(&canon) {
                prog.modules[mod_id].closure_to_symbol.insert(cv, sym);
            }
        }
        if let Some(im) = prog.modules[mod_id].tree.module.as_ref() {
            let names_and_cvs: Vec<(String, Option<u16>)> = im
                .bindings
                .iter()
                .map(|b| {
                    (
                        prog.modules[mod_id].tree.names.name(b.name).to_owned(),
                        b.closure_index,
                    )
                })
                .collect();
            for (bname, cv_opt) in names_and_cvs {
                if let Some(cv) = cv_opt
                    && let Some(&sym) = prog.modules[mod_id].closure_to_symbol.get(&cv)
                {
                    prog.modules[mod_id].value_symbols.insert(bname, sym);
                }
            }
        }
    }

    collect_inline_update_txs(prog);
}

/// Register inline `update(target, (d) => { ... })` arrows inside `App` modules as anonymous
/// `LinkedTx` entries so `tx.rs` compiles them through the full Perceus linear pipeline and
/// `view.rs` hoists `onPress={() => update(m, (d) => ...)}` handlers cleanly.
fn collect_inline_update_txs(prog: &mut LinkedProgram) {
    for mod_id in 0..prog.modules.len() {
        if prog.modules[mod_id].role != ModuleRole::App {
            continue;
        }
        let fn_count = prog.modules[mod_id].tree.functions.len();
        let mut found_inlines: Vec<(FunctionId, usize, usize, u32, FunctionId, Span)> = Vec::new();
        for fn_id in 1..fn_count {
            let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
            let mut cursor = 0usize;
            while cursor + 2 < ops_len {
                let is_update = {
                    let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
                    if let IrOp::Bytecode(
                        Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                    ) = ops[cursor].op
                    {
                        matches!(
                            prog.resolve_fn_closure_symbol(mod_id, fn_id, cv),
                            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Update))
                        )
                    } else {
                        false
                    }
                };
                if is_update {
                    let matched = {
                        let func = &prog.modules[mod_id].tree.functions[fn_id];
                        let ops = &func.ops;
                        let mut hit = None;
                        for cand in (cursor + 2)..ops_len {
                            if let IrOp::Bytecode(Instruction::Call(2)) = ops[cand].op
                                && let Some(slices) = crate::engine::compiler::ui::reference::split_balanced_arg_slices(
                                    ops,
                                    (cursor + 1)..cand,
                                    2,
                                )
                            {
                                let mut s1 = slices[1].clone();
                                while s1.start < s1.end
                                    && matches!(
                                        ops[s1.start].op,
                                        IrOp::UiMark(_)
                                            | IrOp::EnterScope(_)
                                            | IrOp::LeaveScope(_)
                                    )
                                {
                                    s1.start += 1;
                                }
                                while s1.end > s1.start
                                    && matches!(
                                        ops[s1.end - 1].op,
                                        IrOp::UiMark(_)
                                            | IrOp::EnterScope(_)
                                            | IrOp::LeaveScope(_)
                                    )
                                {
                                    s1.end -= 1;
                                }
                                if s1.len() == 1
                                    && let IrOp::MakeClosure(mc) = ops[s1.start].op
                                    && let Some(IrConstant::Child(inline_fid)) =
                                        func.constants.get(mc as usize)
                                {
                                    hit = Some((cand + 1, s1.start, mc, *inline_fid));
                                }
                                break;
                            }
                        }
                        hit
                    };
                    if let Some((next_c, make_op_idx, mc, inline_fid)) = matched {
                        let inline_fn = &prog.modules[mod_id].tree.functions[inline_fid];
                        if inline_fn.closure_variables.is_empty()
                            && !prog
                                .txs
                                .iter()
                                .any(|t| t.module_id == mod_id && t.body_fn_id == inline_fid)
                            && !found_inlines
                                .iter()
                                .any(|&(_, _, _, _, f, _)| f == inline_fid)
                        {
                            found_inlines.push((
                                fn_id,
                                cursor,
                                make_op_idx,
                                mc,
                                inline_fid,
                                inline_fn.source.span,
                            ));
                        }
                        cursor = next_c;
                        continue;
                    }
                }
                cursor += 1;
            }
        }
        for (owner_fid, call_cursor, make_op_idx, mc, inline_fid, span) in found_inlines {
            let tx_idx = prog.txs.len();
            let tx_id = tx_idx as u16;
            let local_name = format!("__inline_update_{tx_id}");
            let mangled_name = mangle_symbol_name(mod_id, &local_name);
            let stable_key = format!("{}::{local_name}", prog.modules[mod_id].logical_path);
            prog.txs.push(LinkedTx {
                tx_id,
                stable_key,
                module_id: mod_id,
                binding_id: usize::MAX,
                body_fn_id: inline_fid,
                local_name,
                mangled_name,
                span,
            });
            prog.inline_update_txs.insert(
                (mod_id, owner_fid, call_cursor),
                InlineUpdateSite {
                    tx_idx,
                    owner_fn: owner_fid,
                    make_op_idx,
                    const_idx: mc,
                    inline_fn: inline_fid,
                },
            );
        }
    }
}

#[must_use]
pub fn mangle_symbol_name(mod_id: ModuleId, local_name: &str) -> String {
    let mut clean = String::with_capacity(local_name.len() + 12);
    clean.push_str("__pui_m");
    clean.push_str(&mod_id.to_string());
    clean.push('_');
    for ch in local_name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            clean.push(ch);
        } else {
            clean.push('_');
        }
    }
    clean
}

fn function_is_jsx_component(tree: &FunctionTree<'_>, fn_id: FunctionId, local_name: &str) -> bool {
    // 1. Directly owns a `FrontEndJsxNode`!
    if tree.jsx_views.iter().any(|n| n.owner_function == fn_id) {
        return true;
    }
    // 2. Explicit return type `PuiElement` / `PuiNode` / `JSX.Element` on an uppercase function
    if local_name
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_uppercase)
    {
        for (fid, rty) in &tree.ui_meta.return_types {
            if *fid == fn_id
                && let UiTypeExpr::Ref { name, .. } = rty
                && matches!(
                    name.as_str(),
                    "PuiElement" | "PuiNode" | "JSX.Element" | "Element"
                )
            {
                return true;
            }
        }
    }
    false
}

/// Walk `tree.functions[0].ops` (authored body after the module hoist prefix) and record
/// `closure_index -> op_slice` for every top-level `InitializeVarRef(cv)` / `PutVarRef(cv)`.
fn collect_top_level_initializer_slices(tree: &FunctionTree<'_>) -> BTreeMap<u16, Range<usize>> {
    let mut map = BTreeMap::new();
    let ops = &tree.functions[0].ops;
    let body_start = match (ops.first(), ops.get(1)) {
        (
            Some(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushThis),
                ..
            }),
            Some(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(target)),
                ..
            }),
        ) => (*target as usize).min(ops.len()),
        _ => 0,
    };

    let mut depth: isize = 0;
    let mut last_depth_zero = body_start;
    for (idx, sop) in ops.iter().enumerate().skip(body_start) {
        if depth == 0 {
            last_depth_zero = idx;
        }
        match sop.op {
            IrOp::Bytecode(
                Instruction::InitializeVarRef(cv)
                | Instruction::PutVarRef(cv)
                | Instruction::InitializeModuleImportCollision(cv),
            ) if depth == 1 => {
                map.entry(cv).or_insert(last_depth_zero..idx);
                depth = 0;
                last_depth_zero = idx + 1;
                continue;
            }
            _ => {}
        }
        let (popped, pushed) = sop.op.stack_effect();
        depth = (depth - popped as isize).max(0) + pushed as isize;
    }
    map
}

fn classify_top_level_initializer(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    bid: usize,
    bname: &str,
    role: ModuleRole,
    is_const_decl: bool,
    init_range: Option<Range<usize>>,
    _strict_mode: bool,
) -> ResolvedSymbol {
    let mangled = mangle_symbol_name(mod_id, bname);
    let default_span = {
        let off = find_decl_offset(&prog.modules[mod_id].raw_source, bname);
        dummy_span_from_offset(&prog.modules[mod_id].raw_source, off)
    };

    if let Some(range) = init_range.clone() {
        // 1. Direct arrow / function expression: `export const init = () => ({ ... });` or `const Card = (props) => <View/>;`
        if let Some(child_fn_id) = extract_single_closure_expr(&prog.modules[mod_id].tree, &range) {
            let fn_span = prog.modules[mod_id].tree.functions[child_fn_id].source.span;
            let is_comp = function_is_jsx_component(&prog.modules[mod_id].tree, child_fn_id, bname);
            return if is_comp {
                let cid = prog.components.len();
                prog.components.push(LinkedComponent {
                    comp_id: cid,
                    module_id: mod_id,
                    binding_id: Some(bid),
                    fn_id: child_fn_id,
                    role,
                    local_name: bname.to_owned(),
                    mangled_name: mangled,
                    span: fn_span,
                });
                ResolvedSymbol::Component(cid)
            } else {
                let hid = prog.helpers.len();
                prog.helpers.push(LinkedHelper {
                    helper_id: hid,
                    module_id: mod_id,
                    binding_id: Some(bid),
                    fn_id: child_fn_id,
                    role,
                    local_name: bname.to_owned(),
                    mangled_name: mangled,
                    span: fn_span,
                });
                ResolvedSymbol::Helper(hid)
            };
        }

        // 2. Top-level intrinsic call: `tx(...)`, `port(...)`, `buffer(...)`, `defineApp(...)`, `defineTheme(...)`
        if let Some((callee_sym, argc, arg_ranges, call_span)) =
            extract_top_level_call(prog, mod_id, &range)
        {
            match callee_sym {
                ResolvedSymbol::Intrinsic(IntrinsicKind::Tx) if argc >= 1 => {
                    // `PUI201` withdrawn (`D1`/`D20`): non-const / inline transactions are allowed.
                    let _ = is_const_decl;
                    if let Some(body_fn_id) =
                        extract_single_closure_expr(&prog.modules[mod_id].tree, &arg_ranges[0])
                    {
                        let tx_id = prog.txs.len() as u16;
                        let stable_key =
                            format!("{}::{}", prog.modules[mod_id].logical_path, bname);
                        let fn_span = prog.modules[mod_id].tree.functions[body_fn_id].source.span;
                        let idx = prog.txs.len();
                        prog.txs.push(LinkedTx {
                            tx_id,
                            stable_key,
                            module_id: mod_id,
                            binding_id: bid,
                            body_fn_id,
                            local_name: bname.to_owned(),
                            mangled_name: mangled,
                            span: fn_span,
                        });
                        return ResolvedSymbol::Tx(idx);
                    }
                }
                ResolvedSymbol::Intrinsic(IntrinsicKind::Port) if argc >= 2 => {
                    if let Some(cap) =
                        extract_string_literal(&prog.modules[mod_id].tree, &arg_ranges[0])
                    {
                        let members = extract_port_members(prog, mod_id, &arg_ranges[1], call_span);
                        let port_id = prog.ports.len() as u16;
                        let idx = prog.ports.len();
                        prog.ports.push(LinkedPort {
                            port_id,
                            module_id: mod_id,
                            binding_id: bid,
                            local_name: bname.to_owned(),
                            mangled_name: mangled,
                            capability: cap,
                            members,
                            span: call_span,
                        });
                        return ResolvedSymbol::Port(idx);
                    }
                }
                ResolvedSymbol::Intrinsic(IntrinsicKind::Buffer) if argc >= 2 => {
                    let ctor_name =
                        extract_global_ident(prog, mod_id, &arg_ranges[0]).unwrap_or_default();
                    let elem_kind = BufferElemKind::from_ctor_name(&ctor_name)
                        .unwrap_or(BufferElemKind::Float64);
                    let len = extract_usize_literal(&prog.modules[mod_id].tree, &arg_ranges[1])
                        .unwrap_or(0);
                    let buffer_id = prog.buffers.len() as u16;
                    let idx = prog.buffers.len();
                    prog.buffers.push(LinkedBuffer {
                        buffer_id,
                        module_id: mod_id,
                        binding_id: bid,
                        local_name: bname.to_owned(),
                        mangled_name: mangled,
                        elem_kind,
                        length: len,
                        span: call_span,
                    });
                    return ResolvedSymbol::Buffer(idx);
                }
                ResolvedSymbol::Intrinsic(IntrinsicKind::DefineApp) if argc >= 1 => {
                    if role != ModuleRole::Framework {
                        extract_define_app(prog, mod_id, &arg_ranges[0], call_span);
                    }
                }
                ResolvedSymbol::Intrinsic(IntrinsicKind::DefineTheme) if argc >= 1 => {
                    if role != ModuleRole::Framework {
                        prog.has_theme_module = true;
                    }
                }
                _ => {}
            }
        }
    }

    let cid = prog.consts.len();
    prog.consts.push(LinkedConst {
        const_id: cid,
        module_id: mod_id,
        binding_id: bid,
        is_const_decl,
        local_name: bname.to_owned(),
        mangled_name: mangled,
        init_ops: init_range,
        span: default_span,
    });
    ResolvedSymbol::Const(cid)
}

fn inspect_standalone_top_level_calls(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    _strict_mode: bool,
) {
    if prog.modules[mod_id].role == ModuleRole::Framework {
        return;
    }
    // Scan depth-0..depth-1..Drop statement slices in `functions[0]`
    let slices: Vec<Range<usize>> = {
        let ops = &prog.modules[mod_id].tree.functions[0].ops;
        let body_start = match (ops.first(), ops.get(1)) {
            (
                Some(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushThis),
                    ..
                }),
                Some(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::IfFalse(t)),
                    ..
                }),
            ) => (*t as usize).min(ops.len()),
            _ => 0,
        };
        let mut out = Vec::new();
        let mut depth: isize = 0;
        let mut stmt_start = body_start;
        for (idx, sop) in ops.iter().enumerate().skip(body_start) {
            if depth == 0 {
                stmt_start = idx;
            }
            if depth == 1 && matches!(sop.op, IrOp::Bytecode(Instruction::Drop)) {
                out.push(stmt_start..idx);
                depth = 0;
                stmt_start = idx + 1;
                continue;
            }
            let (popped, pushed) = sop.op.stack_effect();
            depth = (depth - popped as isize).max(0) + pushed as isize;
        }
        out
    };

    for range in slices {
        if let Some((callee_sym, argc, arg_ranges, call_span)) =
            extract_top_level_call(prog, mod_id, &range)
        {
            match callee_sym {
                ResolvedSymbol::Intrinsic(IntrinsicKind::DefineApp) if argc >= 1 => {
                    if prog.app.is_none() {
                        extract_define_app(prog, mod_id, &arg_ranges[0], call_span);
                    }
                }
                ResolvedSymbol::Intrinsic(IntrinsicKind::DefineTheme) if argc >= 1 => {
                    // `D11`: PocketJS's tools evaluate `theme.ts` when generating the style table.
                    prog.has_theme_module = true;
                }
                _ => {}
            }
        }
    }
}

fn extract_single_closure_expr(
    tree: &FunctionTree<'_>,
    range: &Range<usize>,
) -> Option<FunctionId> {
    let ops = &tree.functions[0].ops[range.clone()];
    let mut closure_const = None;
    for sop in ops {
        match sop.op {
            IrOp::UiMark(_) | IrOp::Bytecode(Instruction::SetName(_)) => {}
            IrOp::MakeClosure(c) if closure_const.is_none() => closure_const = Some(c),
            _ => return None,
        }
    }
    match tree.functions[0].constants.get(closure_const? as usize)? {
        IrConstant::Child(fid) => Some(*fid),
        _ => None,
    }
}

fn extract_top_level_call(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    range: &Range<usize>,
) -> Option<(ResolvedSymbol, usize, Vec<Range<usize>>, Span)> {
    let m = &prog.modules[mod_id];
    let ops = &m.tree.functions[0].ops;
    if range.is_empty() {
        return None;
    }
    // Trim trailing `SetName` / `UiMark`
    let mut end = range.end;
    while end > range.start
        && matches!(
            ops[end - 1].op,
            IrOp::UiMark(_) | IrOp::Bytecode(Instruction::SetName(_))
        )
    {
        end -= 1;
    }
    if end <= range.start {
        return None;
    }
    let call_idx = end - 1;
    let IrOp::Bytecode(Instruction::Call(argc_u16)) = ops[call_idx].op else {
        return None;
    };
    let argc = usize::from(argc_u16);

    // Partition `range.start .. call_idx` into `[callee_range, arg_0_range, ..., arg_{argc-1}_range]` by stack depth!
    let mut sub_ranges: Vec<Range<usize>> = Vec::with_capacity(argc + 1);
    let mut depth: isize = 0;
    let mut seg_start = range.start;
    for (idx, sop) in ops.iter().enumerate().take(call_idx).skip(range.start) {
        let (popped, pushed) = sop.op.stack_effect();
        if popped == 0 && pushed == 0 {
            continue;
        }
        let next_depth = (depth - popped as isize) + pushed as isize;
        let expected_slot = sub_ranges.len() as isize + 1;
        if next_depth == expected_slot && sub_ranges.len() <= argc {
            // Check if the next op consumes this value (e.g. `.member` or binary op) before finalizing segment!
            sub_ranges.push(seg_start..(idx + 1));
            seg_start = idx + 1;
        } else if next_depth <= sub_ranges.len() as isize {
            // The previous segment continued (e.g. `GetVarRef` -> `GetField` or binary `+`)!
            while sub_ranges.len() as isize >= next_depth && !sub_ranges.is_empty() {
                let prev = sub_ranges.pop().unwrap();
                seg_start = prev.start;
            }
            if next_depth == (sub_ranges.len() as isize + 1) {
                sub_ranges.push(seg_start..(idx + 1));
                seg_start = idx + 1;
            }
        }
        depth = next_depth;
    }

    if sub_ranges.len() != argc + 1 {
        return None;
    }
    let callee_range = sub_ranges.remove(0);
    let callee_sym = extract_symbol_ref(prog, mod_id, &callee_range)?;
    let call_off = ops[call_idx].pc_site.map_or(0, |s| s.as_usize());
    let call_span = dummy_span_from_offset(&m.raw_source, call_off);
    Some((callee_sym, argc, sub_ranges, call_span))
}

fn extract_symbol_ref(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    range: &Range<usize>,
) -> Option<ResolvedSymbol> {
    let m = &prog.modules[mod_id];
    let ops = &m.tree.functions[0].ops[range.clone()];
    let mut base_sym: Option<ResolvedSymbol> = None;
    for sop in ops {
        match sop.op {
            IrOp::UiMark(_) => {}
            IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv))
                if base_sym.is_none() =>
            {
                base_sym = m.closure_to_symbol.get(&cv).copied();
            }
            IrOp::Bytecode(Instruction::GetField(key_c)) => {
                if let Some(ResolvedSymbol::Namespace(ns_mod)) = base_sym {
                    let field = ir_const_string(&m.tree.functions[0], key_c)?;
                    base_sym = prog.modules.get(ns_mod)?.value_exports.get(&field).copied();
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    base_sym
}

fn extract_string_literal(tree: &FunctionTree<'_>, range: &Range<usize>) -> Option<String> {
    for sop in &tree.functions[0].ops[range.clone()] {
        match sop.op {
            IrOp::UiMark(_) => {}
            IrOp::PushConstant(c) => return ir_const_string(&tree.functions[0], c),
            _ => return None,
        }
    }
    None
}

fn extract_usize_literal(tree: &FunctionTree<'_>, range: &Range<usize>) -> Option<usize> {
    for sop in &tree.functions[0].ops[range.clone()] {
        match sop.op {
            IrOp::UiMark(_) => {}
            IrOp::Bytecode(Instruction::PushI32(n)) if n >= 0 => return Some(n as usize),
            IrOp::PushConstant(c) => match tree.functions[0].constants.get(c as usize)? {
                IrConstant::Primitive(PrimitiveValue::Int(n)) if *n >= 0 => {
                    return Some(*n as usize);
                }
                IrConstant::Primitive(PrimitiveValue::Float(f)) if *f >= 0.0 => {
                    return Some(*f as usize);
                }
                _ => return None,
            },
            _ => return None,
        }
    }
    None
}

fn extract_global_ident(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    range: &Range<usize>,
) -> Option<String> {
    let ops = &prog.modules[mod_id].tree.functions[0].ops[range.clone()];
    for sop in ops {
        match sop.op {
            IrOp::UiMark(_) => {}
            IrOp::Bytecode(Instruction::GetVar(cv)) => {
                return prog.resolve_fn_global_name(mod_id, 0, cv);
            }
            _ => return None,
        }
    }
    None
}

/// Extract `{ key_0: val_range_0, ... }` property slices from an `Instruction::Object` expression range.
fn extract_object_literal_fields(
    tree: &FunctionTree<'_>,
    range: &Range<usize>,
) -> Vec<(String, Range<usize>)> {
    let ops = &tree.functions[0].ops;
    let mut start = range.start;
    while start < range.end && matches!(ops[start].op, IrOp::UiMark(_)) {
        start += 1;
    }
    if start >= range.end || !matches!(ops[start].op, IrOp::Bytecode(Instruction::Object)) {
        return Vec::new();
    }
    let mut fields = Vec::new();
    let mut depth: isize = 1; // object on stack
    let mut prop_start = start + 1;
    for (idx, sop) in ops.iter().enumerate().take(range.end).skip(start + 1) {
        if depth == 2
            && let IrOp::Bytecode(Instruction::DefineField(key_c)) = sop.op
        {
            if let Some(k) = ir_const_string(&tree.functions[0], key_c) {
                fields.push((k, prop_start..idx));
            }
            depth = 1;
            prop_start = idx + 1;
            continue;
        }
        let (popped, pushed) = sop.op.stack_effect();
        depth = (depth - popped as isize) + pushed as isize;
    }
    fields
}

fn extract_port_members(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    obj_range: &Range<usize>,
    fallback_span: Span,
) -> Vec<PortMemberDecl> {
    let fields = extract_object_literal_fields(&prog.modules[mod_id].tree, obj_range);
    let mut members = Vec::with_capacity(fields.len());
    for (op_idx, (mname, val_range)) in fields.into_iter().enumerate() {
        // Look for `CallTypeArgs(ta_idx)` inside `val_range`
        let mut type_args: Vec<UiTypeExpr> = Vec::new();
        {
            let tree = &prog.modules[mod_id].tree;
            for sop in &tree.functions[0].ops[val_range.clone()] {
                if let IrOp::UiMark(mid) = sop.op
                    && let Some(UiMarkKind::CallTypeArgs(ta_idx)) =
                        tree.ui_meta.marks.get(mid as usize)
                    && let Some((tas, _)) = tree.ui_meta.call_type_args.get(*ta_idx as usize)
                {
                    type_args = tas.clone();
                }
            }
        }
        let kind = match extract_top_level_call(prog, mod_id, &val_range) {
            Some((ResolvedSymbol::Intrinsic(IntrinsicKind::Request), _, _, _)) => {
                PortMemberKind::Request
            }
            Some((ResolvedSymbol::Intrinsic(IntrinsicKind::Stream), _, _, _)) => {
                PortMemberKind::Stream
            }
            _ => PortMemberKind::Command,
        };
        let (param_types, result_type) = match kind {
            PortMemberKind::Command => {
                let pts = match type_args.first() {
                    Some(UiTypeExpr::Tuple { elems, .. }) => elems.clone(),
                    Some(other) => vec![other.clone()],
                    None => Vec::new(),
                };
                (pts, None)
            }
            PortMemberKind::Request => {
                let pts = match type_args.first() {
                    Some(UiTypeExpr::Tuple { elems, .. }) => elems.clone(),
                    Some(other) => vec![other.clone()],
                    None => Vec::new(),
                };
                let res = type_args.get(1).cloned();
                (pts, res)
            }
            PortMemberKind::Stream => (Vec::new(), type_args.first().cloned()),
        };
        members.push(PortMemberDecl {
            op_index: op_idx as u16,
            name: mname,
            kind,
            param_types,
            result_type,
            span: fallback_span,
        });
    }
    members
}

fn extract_define_app(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    obj_range: &Range<usize>,
    span: Span,
) {
    let fields = extract_object_literal_fields(&prog.modules[mod_id].tree, obj_range);
    let mut init_sym = None;
    let mut view_sym = None;
    let mut subscriptions_sym = None;
    let mut migrate_sym = None;
    let mut on_error_sym = None;
    let mut schema_override = None;
    let mut queue_capacity = None;

    for (key, val_range) in fields {
        match key.as_str() {
            "init" => {
                init_sym =
                    resolve_or_register_app_callback(prog, mod_id, &val_range, "__pui_init", false);
            }
            "view" => {
                view_sym = resolve_or_register_app_callback(
                    prog,
                    mod_id,
                    &val_range,
                    "__pui_root_view",
                    true,
                );
            }
            "subscriptions" => {
                subscriptions_sym = resolve_or_register_app_callback(
                    prog,
                    mod_id,
                    &val_range,
                    "__pui_subs_fn",
                    false,
                );
            }
            "migrate" => {
                migrate_sym = resolve_or_register_app_callback(
                    prog,
                    mod_id,
                    &val_range,
                    "__pui_migrate_fn",
                    false,
                );
            }
            "onError" => {
                on_error_sym = resolve_or_register_app_callback(
                    prog,
                    mod_id,
                    &val_range,
                    "__pui_on_error",
                    false,
                );
            }
            "schema" => {
                schema_override = extract_string_literal(&prog.modules[mod_id].tree, &val_range)
                    .or_else(|| {
                        extract_usize_literal(&prog.modules[mod_id].tree, &val_range)
                            .map(|n| n.to_string())
                    });
            }
            "queueCapacity" => {
                queue_capacity = extract_usize_literal(&prog.modules[mod_id].tree, &val_range);
            }
            _ => {}
        }
    }

    prog.app = Some(LinkedApp {
        module_id: mod_id,
        init_sym,
        view_sym,
        subscriptions_sym,
        migrate_sym,
        on_error_sym,
        schema_override,
        queue_capacity,
        span,
    });
}

fn resolve_or_register_app_callback(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    val_range: &Range<usize>,
    synth_name: &str,
    prefer_component: bool,
) -> Option<ResolvedSymbol> {
    if let Some(sym) = extract_symbol_ref(prog, mod_id, val_range) {
        // If `view: RootView` was classified as `Helper` (e.g., delegates to `<Child/>` via a helper or has no direct JSX),
        // promote it to `Component` when `prefer_component` is true!
        if prefer_component && let ResolvedSymbol::Helper(hid) = sym {
            let h = prog.helpers[hid].clone();
            let cid = prog.components.len();
            prog.components.push(LinkedComponent {
                comp_id: cid,
                module_id: h.module_id,
                binding_id: h.binding_id,
                fn_id: h.fn_id,
                role: h.role,
                local_name: h.local_name,
                mangled_name: h.mangled_name,
                span: h.span,
            });
            return Some(ResolvedSymbol::Component(cid));
        }
        return Some(sym);
    }
    if let Some(fn_id) = extract_single_closure_expr(&prog.modules[mod_id].tree, val_range) {
        let role = prog.modules[mod_id].role;
        let fn_span = prog.modules[mod_id].tree.functions[fn_id].source.span;
        let mangled = mangle_symbol_name(mod_id, synth_name);
        if prefer_component {
            let cid = prog.components.len();
            prog.components.push(LinkedComponent {
                comp_id: cid,
                module_id: mod_id,
                binding_id: None,
                fn_id,
                role,
                local_name: synth_name.to_owned(),
                mangled_name: mangled,
                span: fn_span,
            });
            return Some(ResolvedSymbol::Component(cid));
        }
        let hid = prog.helpers.len();
        prog.helpers.push(LinkedHelper {
            helper_id: hid,
            module_id: mod_id,
            binding_id: None,
            fn_id,
            role,
            local_name: synth_name.to_owned(),
            mangled_name: mangled,
            span: fn_span,
        });
        return Some(ResolvedSymbol::Helper(hid));
    }
    None
}

fn dummy_span_from_offset(source: &str, byte_offset: usize) -> Span {
    let off = byte_offset.min(source.len());
    let mut line = 1u32;
    let mut col = 1u32;
    for ch in source[..off].chars() {
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    let p = Position {
        byte_offset: off,
        line,
        column: col,
    };
    Span::new(p, p)
}

// ============================================================================
// `PUI201` Check (`tx(...)` called inside non-root function) & Reachability
// ============================================================================

fn check_pui201_non_toplevel_tx(prog: &mut LinkedProgram, strict_mode: bool) {
    // `PUI201` withdrawn (`D1`/`D20`): nested `tx(...)` and inline `update(...)` are allowed.
    let _ = (prog, strict_mode);
}

fn compute_reachability(prog: &mut LinkedProgram) {
    let mut fn_queue: Vec<(ModuleId, FunctionId)> = Vec::new();

    let enqueue_sym =
        |sym: ResolvedSymbol, prog: &mut LinkedProgram, q: &mut Vec<(ModuleId, FunctionId)>| {
            match sym {
                ResolvedSymbol::Helper(hid) => {
                    if prog.reachable_helpers.insert(hid) {
                        q.push((prog.helpers[hid].module_id, prog.helpers[hid].fn_id));
                    }
                }
                ResolvedSymbol::Component(cid) => {
                    if prog.reachable_components.insert(cid) {
                        q.push((prog.components[cid].module_id, prog.components[cid].fn_id));
                    }
                }
                ResolvedSymbol::Tx(tid) => {
                    if prog.reachable_txs.insert(tid) {
                        q.push((prog.txs[tid].module_id, prog.txs[tid].body_fn_id));
                    }
                }
                _ => {}
            }
        };

    if let Some(app) = prog.app.clone() {
        for sym in [
            app.init_sym,
            app.view_sym,
            app.subscriptions_sym,
            app.migrate_sym,
            app.on_error_sym,
        ]
        .into_iter()
        .flatten()
        {
            enqueue_sym(sym, prog, &mut fn_queue);
        }
    } else {
        // Library/check mode without `defineApp`: analyze all App helpers, components, and txs!
        for hid in 0..prog.helpers.len() {
            if prog.helpers[hid].role == ModuleRole::App && prog.reachable_helpers.insert(hid) {
                fn_queue.push((prog.helpers[hid].module_id, prog.helpers[hid].fn_id));
            }
        }
        for cid in 0..prog.components.len() {
            if prog.components[cid].role == ModuleRole::App && prog.reachable_components.insert(cid)
            {
                fn_queue.push((prog.components[cid].module_id, prog.components[cid].fn_id));
            }
        }
        for tid in 0..prog.txs.len() {
            if prog.reachable_txs.insert(tid) {
                fn_queue.push((prog.txs[tid].module_id, prog.txs[tid].body_fn_id));
            }
        }
    }

    let mut visited_fns: BTreeSet<(ModuleId, FunctionId)> = BTreeSet::new();
    while let Some((mod_id, fn_id)) = fn_queue.pop() {
        if !visited_fns.insert((mod_id, fn_id)) {
            continue;
        }
        // Discover nested closures (`MakeClosure(c)`) and referenced module symbols (`GetVarRef(cv)`)
        let (child_fns, ref_syms) = {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            let mut cfns = Vec::new();
            let mut syms = Vec::new();
            for sop in &func.ops {
                match sop.op {
                    IrOp::MakeClosure(c) => {
                        if let Some(IrConstant::Child(cid)) = func.constants.get(c as usize) {
                            cfns.push(*cid);
                        }
                    }
                    IrOp::Bytecode(
                        Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                    ) => {
                        if let Some(sym) = prog.resolve_fn_closure_symbol(mod_id, fn_id, cv) {
                            syms.push(sym);
                        }
                    }
                    _ => {}
                }
            }
            (cfns, syms)
        };

        for cf in child_fns {
            fn_queue.push((mod_id, cf));
        }
        for sym in ref_syms {
            enqueue_sym(sym, prog, &mut fn_queue);
        }
        // Mark any inline `update(target, (d) => ...)` inside this reachable function as a reachable `tx`!
        let inline_tids: Vec<usize> = prog
            .inline_update_txs
            .iter()
            .filter_map(|(&(m, f, _), site)| (m == mod_id && f == fn_id).then_some(site.tx_idx))
            .collect();
        for tid in inline_tids {
            enqueue_sym(ResolvedSymbol::Tx(tid), prog, &mut fn_queue);
        }
    }
}

fn check_unwired_app_lifecycle_exports(prog: &mut LinkedProgram, strict_mode: bool) {
    let Some(app) = prog.app.clone() else {
        return;
    };
    let app_span = prog.span_of(app.module_id, app.span);
    let mut reported_helpers: BTreeSet<usize> = BTreeSet::new();

    for (hook_name, is_wired, effect_desc) in [
        (
            "subscriptions",
            app.subscriptions_sym.is_some(),
            "timers, frame ticks, and button listeners declared in it will never run",
        ),
        (
            "migrate",
            app.migrate_sym.is_some(),
            "schema upgrades during state-preserving reload will fall back to `init()`",
        ),
    ] {
        if is_wired {
            continue;
        }
        let mut candidate_hids: Vec<usize> = Vec::new();
        for (mid, m) in prog.modules.iter().enumerate() {
            if m.role != ModuleRole::App {
                continue;
            }
            if let Some(&ResolvedSymbol::Helper(hid)) = m.value_exports.get(hook_name)
                && prog.helpers.get(hid).is_some_and(|h| {
                    h.role == ModuleRole::App && !prog.reachable_helpers.contains(&hid)
                })
                && !candidate_hids.contains(&hid)
            {
                candidate_hids.push(hid);
            }
            if mid == app.module_id {
                for h in &prog.helpers {
                    if h.module_id == mid
                        && h.role == ModuleRole::App
                        && h.local_name == hook_name
                        && !prog.reachable_helpers.contains(&h.helper_id)
                        && !candidate_hids.contains(&h.helper_id)
                    {
                        candidate_hids.push(h.helper_id);
                    }
                }
            }
        }

        for hid in candidate_hids {
            if !reported_helpers.insert(hid) {
                continue;
            }
            let h = prog.helpers[hid].clone();
            let decl_file = prog.modules[h.module_id].logical_path.clone();
            let decl_span = prog.span_of(h.module_id, h.span);
            let mut diag = UiDiagnostic::for_code(
                "PUI705",
                strict_mode,
                app_span.clone(),
                format!(
                    "`{hook_name}` is defined in `{decl_file}` but is not wired into `defineApp({{ ... }})`; {effect_desc}."
                ),
                format!(
                    "Pass `{hook_name}` to `defineApp({{ init, view, {hook_name} }})`, or remove/rename the unused `{hook_name}` function."
                ),
            );
            diag.related.push(UiRelatedSpan {
                message: format!("Unwired `{hook_name}` function is declared here."),
                span: decl_span,
            });
            prog.diagnostics.push(diag);
        }
    }
}

// ============================================================================
// D21: npm Package Resolution (`exports`/`module`/`main`), CommonJS Interop,
// Static Literal `import("./spec")`, and Device Global Check (`PUI730`)
// ============================================================================

/// Split a bare npm specifier into `(package_name, subpath)` where `subpath` is `"."` or `"./..."`.
fn split_bare_package_specifier(spec: &str) -> (&str, String) {
    if let Some(rest) = spec.strip_prefix('@') {
        let mut parts = rest.splitn(3, '/');
        if let (Some(scope), Some(name)) = (parts.next(), parts.next()) {
            let pkg_len = 1 + scope.len() + 1 + name.len();
            let pkg_name = &spec[..pkg_len];
            let sub = parts
                .next()
                .filter(|s| !s.is_empty())
                .map_or_else(|| ".".to_owned(), |s| format!("./{s}"));
            return (pkg_name, sub);
        }
    }
    if let Some(slash) = spec.find('/') {
        let pkg = &spec[..slash];
        let rest = &spec[slash + 1..];
        let sub = if rest.is_empty() {
            ".".to_owned()
        } else {
            format!("./{rest}")
        };
        (pkg, sub)
    } else {
        (spec, ".".to_owned())
    }
}

#[derive(Clone, Debug)]
enum MiniJson {
    Null,
    Bool(bool),
    Str(String),
    Arr(Vec<MiniJson>),
    Obj(Vec<(String, MiniJson)>),
}

fn parse_mini_json(src: &str) -> Option<MiniJson> {
    let bytes = src.as_bytes();
    let mut pos = 0usize;
    parse_mini_json_val(bytes, &mut pos, 0)
}

fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && b[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_mini_json_str(b: &[u8], pos: &mut usize) -> Option<String> {
    skip_ws(b, pos);
    if b.get(*pos) != Some(&b'"') {
        return None;
    }
    *pos += 1;
    let mut out = String::new();
    while *pos < b.len() {
        let ch = b[*pos];
        *pos += 1;
        if ch == b'"' {
            return Some(out);
        }
        if ch == b'\\' {
            let esc = *b.get(*pos)?;
            *pos += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => out.push(other as char),
            }
        } else {
            out.push(ch as char);
        }
    }
    None
}

fn parse_mini_json_val(b: &[u8], pos: &mut usize, depth: usize) -> Option<MiniJson> {
    if depth > 32 {
        return None;
    }
    skip_ws(b, pos);
    let ch = *b.get(*pos)?;
    match ch {
        b'"' => Some(MiniJson::Str(parse_mini_json_str(b, pos)?)),
        b'{' => {
            *pos += 1;
            let mut entries = Vec::new();
            loop {
                skip_ws(b, pos);
                if b.get(*pos) == Some(&b'}') {
                    *pos += 1;
                    return Some(MiniJson::Obj(entries));
                }
                let key = parse_mini_json_str(b, pos)?;
                skip_ws(b, pos);
                if b.get(*pos) != Some(&b':') {
                    return None;
                }
                *pos += 1;
                let val = parse_mini_json_val(b, pos, depth + 1)?;
                entries.push((key, val));
                skip_ws(b, pos);
                if b.get(*pos) == Some(&b',') {
                    *pos += 1;
                } else if b.get(*pos) == Some(&b'}') {
                    *pos += 1;
                    return Some(MiniJson::Obj(entries));
                } else {
                    return None;
                }
            }
        }
        b'[' => {
            *pos += 1;
            let mut elems = Vec::new();
            loop {
                skip_ws(b, pos);
                if b.get(*pos) == Some(&b']') {
                    *pos += 1;
                    return Some(MiniJson::Arr(elems));
                }
                let val = parse_mini_json_val(b, pos, depth + 1)?;
                elems.push(val);
                skip_ws(b, pos);
                if b.get(*pos) == Some(&b',') {
                    *pos += 1;
                } else if b.get(*pos) == Some(&b']') {
                    *pos += 1;
                    return Some(MiniJson::Arr(elems));
                } else {
                    return None;
                }
            }
        }
        b't' if b.get(*pos..*pos + 4) == Some(b"true") => {
            *pos += 4;
            Some(MiniJson::Bool(true))
        }
        b'f' if b.get(*pos..*pos + 5) == Some(b"false") => {
            *pos += 5;
            Some(MiniJson::Bool(false))
        }
        b'n' if b.get(*pos..*pos + 4) == Some(b"null") => {
            *pos += 4;
            Some(MiniJson::Null)
        }
        b'-' | b'0'..=b'9' => {
            while *pos < b.len()
                && matches!(b[*pos], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
            {
                *pos += 1;
            }
            Some(MiniJson::Null)
        }
        _ => None,
    }
}

fn extract_pkg_json_field(pkg_json: &str, key: &str) -> Option<MiniJson> {
    let MiniJson::Obj(entries) = parse_mini_json(pkg_json)? else {
        return None;
    };
    entries
        .into_iter()
        .find_map(|(k, v)| (k == key).then_some(v))
}

fn extract_pkg_json_string(pkg_json: &str, key: &str) -> Option<String> {
    match extract_pkg_json_field(pkg_json, key)? {
        MiniJson::Str(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// Resolve a Node/ESM `package.json` `"exports"` target for `subpath` (`"."` or `"./..."`).
fn resolve_pkg_exports(exports: &MiniJson, subpath: &str) -> Option<String> {
    match exports {
        MiniJson::Str(s) => (subpath == ".").then(|| s.clone()),
        MiniJson::Arr(list) => list
            .iter()
            .find_map(|item| resolve_pkg_exports(item, subpath)),
        MiniJson::Obj(entries) => {
            let is_subpath_map = entries.iter().any(|(k, _)| k.starts_with('.'));
            if is_subpath_map {
                // 1. Exact subpath key match
                if let Some((_, val)) = entries.iter().find(|(k, _)| k == subpath) {
                    return resolve_export_condition(val);
                }
                // 2. Wildcard pattern match (`"./*": "./dist/*.js"`)
                for (pat, val) in entries {
                    if let Some(star) = pat.find('*') {
                        let prefix = &pat[..star];
                        let suffix = &pat[star + 1..];
                        if subpath.starts_with(prefix)
                            && subpath.ends_with(suffix)
                            && subpath.len() >= prefix.len() + suffix.len()
                        {
                            let matched = &subpath[prefix.len()..subpath.len() - suffix.len()];
                            if let Some(target) = resolve_export_condition(val) {
                                return Some(target.replace('*', matched));
                            }
                        }
                    }
                }
                None
            } else if subpath == "." {
                resolve_export_condition(exports)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn resolve_export_condition(val: &MiniJson) -> Option<String> {
    match val {
        MiniJson::Str(s) => Some(s.clone()),
        MiniJson::Arr(list) => list.iter().find_map(resolve_export_condition),
        MiniJson::Obj(entries) => {
            for cond in ["import", "module", "default", "require"] {
                if let Some((_, target)) = entries.iter().find(|(k, _)| k == cond)
                    && let Some(resolved) = resolve_export_condition(target)
                {
                    return Some(resolved);
                }
            }
            None
        }
        _ => None,
    }
}

/// Detect whether an ordinary JS/package file is CommonJS (`module.exports` / `exports.` / `require(`).
fn looks_like_commonjs(logical_path: &str, src: &str) -> bool {
    if logical_path.ends_with(".cjs") {
        return true;
    }
    if logical_path.ends_with(".mjs")
        || logical_path.ends_with(".ts")
        || logical_path.ends_with(".tsx")
    {
        return false;
    }
    let has_esm = src.lines().any(|line| {
        let t = line.trim_start();
        t.starts_with("import ")
            || t.starts_with("import{")
            || t.starts_with("export ")
            || t.starts_with("export{")
    });
    if has_esm {
        return false;
    }
    src.contains("module.exports") || src.contains("exports.") || src.contains("require(")
}

/// Wrap a CommonJS module as ESM with static `require("...")` imports bound at link time and
/// named + default interop exports (`D21`, `Implementation §2.3`).
fn wrap_commonjs_as_esm(src: &str) -> String {
    // 1. Collect static `require("spec")` / `require('spec')` string literals
    let mut deps: Vec<String> = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i + 9 < bytes.len() {
        if bytes[i..].starts_with(b"require(")
            && (i == 0
                || !matches!(
                    bytes[i - 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'.'
                ))
        {
            let mut j = i + 8;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if let Some(&q) = bytes.get(j)
                && (q == b'"' || q == b'\'')
            {
                let start = j + 1;
                j = start;
                while j < bytes.len() && bytes[j] != q && bytes[j] != b'\n' {
                    j += 1;
                }
                if bytes.get(j) == Some(&q) {
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if bytes.get(k) == Some(&b')') {
                        let spec = &src[start..j];
                        if !spec.is_empty() && !deps.iter().any(|d| d == spec) {
                            deps.push(spec.to_owned());
                        }
                        i = k + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    // 2. Collect statically recognizable named exports (`exports.foo =`, `module.exports.foo =`,
    //    or top-level `module.exports = { foo, bar }`).
    let mut named_exports: BTreeSet<String> = BTreeSet::new();
    for pat in ["module.exports.", "exports."] {
        let mut cursor = 0usize;
        while let Some(rel) = src[cursor..].find(pat) {
            let start = cursor + rel + pat.len();
            let rest = &src[start..];
            let id_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
                .count();
            if id_len > 0 {
                let ident = &rest[..id_len];
                let after = rest[id_len..].trim_start();
                if after.starts_with('=')
                    && !after.starts_with("==")
                    && ident != "default"
                    && ident != "__esModule"
                    && is_valid_js_ident(ident)
                {
                    named_exports.insert(ident.to_owned());
                }
            }
            cursor = start;
        }
    }
    if let Some(pos) = src.find("module.exports") {
        let after = src[pos + "module.exports".len()..].trim_start();
        if let Some(after_eq) = after.strip_prefix('=')
            && !after_eq.starts_with('=')
        {
            let obj = after_eq.trim_start();
            if let Some(inner) = obj.strip_prefix('{')
                && let Some(close) = inner.find('}')
            {
                for part in inner[..close].split(',') {
                    let key = part.split(':').next().unwrap_or("").trim();
                    if is_valid_js_ident(key) && key != "default" {
                        named_exports.insert(key.to_owned());
                    }
                }
            }
        }
    }

    let mut out = String::with_capacity(src.len() + 256);
    for (idx, dep) in deps.iter().enumerate() {
        out.push_str(&format!("import __pui_cjs_dep_{idx} from \"{dep}\";\n"));
    }
    out.push_str("const __pui_cjs_module = { exports: {} };\n");
    out.push_str("const __pui_cjs_exports = __pui_cjs_module.exports;\n");
    out.push_str("function __pui_cjs_require(id) {\n");
    for (idx, dep) in deps.iter().enumerate() {
        out.push_str(&format!(
            "  if (id === \"{dep}\") return __pui_cjs_dep_{idx};\n"
        ));
    }
    out.push_str("  throw new Error(\"Cannot require module: \" + id);\n}\n");
    out.push_str("(function(module, exports, require) {\n");
    out.push_str(src);
    out.push_str("\n})(__pui_cjs_module, __pui_cjs_exports, __pui_cjs_require);\n");
    out.push_str("export default __pui_cjs_module.exports;\n");
    for name in named_exports {
        out.push_str(&format!(
            "export const {name} = __pui_cjs_module.exports.{name};\n"
        ));
    }
    out
}

fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Rewrite static-literal `import("./foo")` calls into top-level namespace imports +
/// `Promise.resolve(__pui_dyn_N)` so they compile into the single image and resolve immediately
/// (`diagnostics.md §PUI720`, `implementation.md §2.3`).
/// Non-literal `import(expr)` calls are left untouched and caught as `PUI720` errors!
fn rewrite_static_literal_dynamic_imports(src: &str) -> String {
    if !src.contains("import(") {
        return src.to_owned();
    }
    let bytes = src.as_bytes();
    let mut imports_header = String::new();
    let mut body = String::with_capacity(src.len());
    let mut seen_specs: BTreeMap<String, usize> = BTreeMap::new();
    let mut i = 0usize;
    let mut last_copy = 0usize;
    while i + 8 < bytes.len() {
        if bytes[i..].starts_with(b"import(")
            && (i == 0
                || !matches!(
                    bytes[i - 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'.'
                ))
        {
            let mut j = i + 7;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if let Some(&q) = bytes.get(j)
                && (q == b'"' || q == b'\'')
            {
                let start = j + 1;
                j = start;
                while j < bytes.len() && bytes[j] != q && bytes[j] != b'\n' {
                    j += 1;
                }
                if bytes.get(j) == Some(&q) {
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if bytes.get(k) == Some(&b')') {
                        let spec = &src[start..j];
                        let idx = if let Some(&existing) = seen_specs.get(spec) {
                            existing
                        } else {
                            let next = seen_specs.len();
                            seen_specs.insert(spec.to_owned(), next);
                            imports_header.push_str(&format!(
                                "import * as __pui_dyn_{next} from \"{spec}\";\n"
                            ));
                            next
                        };
                        body.push_str(&src[last_copy..i]);
                        body.push_str(&format!("Promise.resolve(__pui_dyn_{idx})"));
                        i = k + 1;
                        last_copy = i;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    if imports_header.is_empty() {
        return src.to_owned();
    }
    body.push_str(&src[last_copy..]);
    format!("{imports_header}{body}")
}

/// Globals provided by quickjs-oxide, the Perceus-UI kernel (timers/microtasks/console),
/// and the PocketJS host (`ui`). References to anything else emit a `PUI730` note (`D21`).
fn is_device_provided_global(name: &str) -> bool {
    matches!(
        name,
        "Object"
            | "Array"
            | "String"
            | "Number"
            | "Boolean"
            | "Symbol"
            | "BigInt"
            | "Math"
            | "Date"
            | "RegExp"
            | "JSON"
            | "Map"
            | "Set"
            | "WeakMap"
            | "WeakSet"
            | "WeakRef"
            | "FinalizationRegistry"
            | "Promise"
            | "Error"
            | "TypeError"
            | "RangeError"
            | "SyntaxError"
            | "ReferenceError"
            | "URIError"
            | "EvalError"
            | "AggregateError"
            | "Proxy"
            | "Reflect"
            | "ArrayBuffer"
            | "SharedArrayBuffer"
            | "DataView"
            | "Int8Array"
            | "Uint8Array"
            | "Uint8ClampedArray"
            | "Int16Array"
            | "Uint16Array"
            | "Int32Array"
            | "Uint32Array"
            | "Float32Array"
            | "Float64Array"
            | "BigInt64Array"
            | "BigUint64Array"
            | "NaN"
            | "Infinity"
            | "undefined"
            | "isNaN"
            | "isFinite"
            | "parseInt"
            | "parseFloat"
            | "encodeURI"
            | "decodeURI"
            | "encodeURIComponent"
            | "decodeURIComponent"
            | "escape"
            | "unescape"
            | "globalThis"
            | "Intl"
            | "console"
            | "setTimeout"
            | "clearTimeout"
            | "setInterval"
            | "clearInterval"
            | "queueMicrotask"
            | "ui"
            | "arguments"
            // Perceus-UI built-in JSX intrinsic tags (valid without explicit value import in TSX).
            | "View"
            | "Text"
            | "Image"
            | "Surface"
            | "TextInput"
            | "ScrollView"
            | "VirtualList"
            | "For"
            | "Show"
            | "Switch"
            | "Match"
            | "Canvas"
            | "Sprite"
    )
}
