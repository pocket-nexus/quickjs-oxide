//! Single-frontend symbolic IR analyzer for per-function read/write summaries (`R`, `W`),
//! call-graph purity, `D17`–`D19` dialect checks (`PUI110`–`PUI120`, `PUI210`–`PUI221`,
//! `PUI301`–`PUI320`, `PUI401`–`PUI403`, `PUI601`–`PUI620`), `share`/`pack` crossing reports,
//! and ordinary-module call reports (`docs/perceus-ui/implementation.md#21-stages`, `#25`, `#26`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::{
    ClosureSource, FunctionKind as BytecodeFunctionKind,
};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::bindings::BindingStorage;
use crate::engine::compiler::model::ir::{FunctionId, IrConstant, IrOp};
use crate::engine::compiler::ui::diag::UiDiagnostic;
use crate::engine::compiler::ui::front_end::UiTypeExpr;
use crate::engine::compiler::ui::jsx::{
    FrontEndJsxAttr, FrontEndJsxAttrValue, FrontEndJsxChild, FrontEndJsxNode,
};
use crate::engine::compiler::ui::model::{DomainId, ModelLayout, ModelType, resolve_type_for_hint};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ModuleRole, ResolvedSymbol, ir_const_string,
};
use crate::engine::compiler::ui::plan::{
    TxExecutionMode, TxPlan, TxWriteKind, TxWriteSite, UnclassifiedDraftUse,
};
use crate::engine::compiler::ui::report::{
    CopyingArrayOpRecord, CrossingReportEntry, OrdinaryCallReportEntry,
};

/// A static dependency path within a mask domain.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelPath {
    Field(Vec<String>),
    ArrayStructure(Vec<String>),
    ArrayElements(Vec<String>),
    Buffer(u16),
}

impl ModelPath {
    #[must_use]
    pub fn depth(&self) -> usize {
        match self {
            Self::Field(p) => p.len(),
            Self::ArrayStructure(p) | Self::ArrayElements(p) => p.len() + 1,
            Self::Buffer(_) => 1,
        }
    }

    #[must_use]
    pub fn parent(&self) -> Self {
        match self {
            Self::Field(p) => {
                if p.len() <= 1 {
                    Self::Field(Vec::new())
                } else {
                    Self::Field(p[..p.len() - 1].to_vec())
                }
            }
            Self::ArrayStructure(p) | Self::ArrayElements(p) => Self::Field(p.clone()),
            Self::Buffer(id) => Self::Buffer(*id),
        }
    }

    #[must_use]
    pub fn display_name(&self) -> String {
        match self {
            Self::Field(p) if p.is_empty() => "<root>".to_owned(),
            Self::Field(p) => p.join("."),
            Self::ArrayStructure(p) => format!("{}.$structure", p.join(".")),
            Self::ArrayElements(p) => format!("{}.$elements", p.join(".")),
            Self::Buffer(id) => format!("$buffer[{id}]"),
        }
    }
}

#[must_use]
pub fn paths_related(write_path: &ModelPath, read_path: &ModelPath) -> bool {
    match (write_path, read_path) {
        (ModelPath::Buffer(a), ModelPath::Buffer(b)) => a == b,
        (ModelPath::Buffer(_), _) | (_, ModelPath::Buffer(_)) => false,
        (ModelPath::Field(w), ModelPath::Field(r)) => is_prefix(w, r) || is_prefix(r, w),
        (ModelPath::Field(w), ModelPath::ArrayStructure(r) | ModelPath::ArrayElements(r)) => {
            is_prefix(w, r)
        }
        (ModelPath::ArrayStructure(w) | ModelPath::ArrayElements(w), ModelPath::Field(r)) => {
            is_prefix(r, w)
        }
        (ModelPath::ArrayStructure(w), ModelPath::ArrayStructure(r)) => {
            is_prefix(w, r) || is_prefix(r, w)
        }
        (ModelPath::ArrayElements(w), ModelPath::ArrayElements(r)) => {
            is_prefix(w, r) || is_prefix(r, w)
        }
        (ModelPath::ArrayStructure(w), ModelPath::ArrayElements(r)) => {
            is_prefix(r, w) && r.len() < w.len()
        }
        (ModelPath::ArrayElements(_), ModelPath::ArrayStructure(_)) => false,
    }
}

fn is_prefix(short: &[String], long: &[String]) -> bool {
    short.len() <= long.len() && long[..short.len()] == *short
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperScalarKind {
    Number,
    Boolean,
    String,
}

#[derive(Clone, Debug)]
pub struct HelperSummary {
    pub helper_id: usize,
    pub param_reads: Vec<BTreeSet<ModelPath>>,
    /// Writes performed through each parameter `0..param_count` (including transitive helper writes).
    pub param_writes: Vec<BTreeSet<ModelPath>>,
    /// Element-domain writes performed through each parameter `0..param_count`.
    pub param_elem_domain_writes: Vec<Vec<(DomainId, ModelPath)>>,
    pub buffer_reads: BTreeSet<u16>,
    pub buffer_writes: BTreeSet<u16>,
    /// Sub-transaction calls executed by this helper: `(caller_param_idx, sub_tx_id, fields, is_array_elem)`.
    pub calls_sub_tx: Vec<(usize, usize, Vec<String>, bool)>,
    /// First mutation site inside this helper (used to report `PUI311` if called from a read-only `View`/`Subscriptions`).
    pub first_mutation_site: Option<(ModuleId, usize, String)>,
    /// True when this helper calls `DraftArray`-only methods (`.swap`, `.removeAt`, `.removeWhere`, `.insert`, `.clear`, `.truncate`, `.move`, `.set`).
    pub uses_draft_array_methods: bool,
    /// Direct helper callees referenced by this helper (used to propagate `tx_called_helpers`).
    pub called_helpers: BTreeSet<usize>,
    /// True when this helper passes a `ModelSlice` to an unknown/unsummarized callee, forcing
    /// callers to conservatively mark the entire passed slice dirty (`Implementation §2.12`).
    pub may_write_unknown: bool,
    pub is_pure: bool,
    pub impure_site: Option<(ModuleId, usize, String)>,
    /// Statically verified primitive return kind (`number | boolean | string`) when provable.
    pub return_scalar_kind: Option<HelperScalarKind>,
    /// True when this helper is synchronous, pure, read-only, and guaranteed never to throw on valid
    /// model values (safe for render-time scalar hoisting out of event handlers).
    pub is_total_for_handler_hoist: bool,
}

#[derive(Clone, Debug)]
pub struct TxWriteSummary {
    pub tx_id: usize,
    pub domain_id: DomainId,
    pub slice_type: Option<ModelType>,
    pub unconditional_writes: BTreeSet<ModelPath>,
    pub conditional_writes: BTreeSet<ModelPath>,
    pub element_domain_writes: Vec<(DomainId, ModelPath)>,
    pub reads: BTreeSet<ModelPath>,
    /// True when this transaction calls a mutating helper or opaque callee with a `ModelSlice`
    /// argument whose writes are not rewritten per-site in `tx.rs` Step 2.
    pub has_uncovered_calls: bool,
}

impl TxWriteSummary {
    #[must_use]
    pub fn all_writes(&self) -> BTreeSet<ModelPath> {
        let mut all = self.unconditional_writes.clone();
        all.extend(self.conditional_writes.iter().cloned());
        all
    }
}

#[derive(Clone, Debug)]
pub struct ReaderSite {
    pub id: usize,
    pub domain_id: DomainId,
    pub owner_component: Option<usize>,
    pub label: String,
    pub paths: BTreeSet<ModelPath>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalFieldKind {
    Number,
    Boolean,
    String,
    AnyVal,
}

#[derive(Clone, Debug)]
pub struct ComponentSummary {
    pub comp_id: usize,
    pub reader_ids: Vec<usize>,
    pub child_components: BTreeSet<usize>,
    pub local_fields: Vec<(String, LocalFieldKind)>,
    /// Count of derived non-scalar `const` value slots (`__pui_VALS`) in this component (`D18`).
    pub derived_val_slots: usize,
}

#[derive(Clone, Debug)]
pub struct ProgramSummaries {
    pub helpers: Vec<HelperSummary>,
    pub txs: Vec<TxWriteSummary>,
    pub components: Vec<ComponentSummary>,
    pub readers: Vec<ReaderSite>,
    pub subscription_reader_id: Option<usize>,
    pub required_capabilities: BTreeSet<String>,
    pub copying_array_ops: Vec<CopyingArrayOpRecord>,
    pub share_pack_crossings: Vec<CrossingReportEntry>,
    pub ordinary_calls: Vec<OrdinaryCallReportEntry>,
    /// Single-use per-transaction plans (`TxPlan`: write-site table + execution mode, `Implementation §2.12`).
    pub tx_plans: Vec<TxPlan>,
    /// `App` helper indices transitively called from `tx(...)` bodies (eligible for `DraftArray` & `subTx` lowering).
    pub tx_called_helpers: BTreeSet<usize>,
}

const MUTATING_ARRAY_METHODS: &[&str] = &[
    "push",
    "pop",
    "shift",
    "unshift",
    "splice",
    "sort",
    "reverse",
    "fill",
    "copyWithin",
];

const DRAFT_LINEAR_ARRAY_METHODS: &[&str] = &[
    "push",
    "pop",
    "shift",
    "unshift",
    "splice",
    "clear",
    "truncate",
    "insert",
    "removeAt",
    "removeWhere",
    "swap",
    "move",
    "sortBy",
];

const STANDARD_ARRAY_READ_OR_COPY_METHODS: &[&str] = &[
    "map",
    "filter",
    "some",
    "every",
    "find",
    "findIndex",
    "findLast",
    "findLastIndex",
    "includes",
    "indexOf",
    "lastIndexOf",
    "reduce",
    "reduceRight",
    "slice",
    "concat",
    "flat",
    "flatMap",
    "join",
    "toSorted",
    "toReversed",
    "toSpliced",
    "with",
    "forEach",
    "entries",
    "keys",
    "values",
];

#[must_use]
pub fn is_impure_global_call(global_name: &str, method: Option<&str>) -> bool {
    matches!(
        (global_name, method),
        ("Date", Some("now") | None)
            | ("Math", Some("random"))
            | ("performance", Some("now"))
            | ("console" | "ui", _)
            | (
                "fetch"
                    | "setTimeout"
                    | "setInterval"
                    | "clearTimeout"
                    | "clearInterval"
                    | "queueMicrotask"
                    | "requestAnimationFrame",
                _,
            )
    )
}

/// Symbolic value tracked on the abstract operand stack while scanning `FunctionIr::ops`.
#[derive(Clone, Debug)]
enum SymVal {
    Unknown,
    Scalar,
    Closure(FunctionId, BTreeMap<u16, SymVal>),
    Symbol(ResolvedSymbol),
    Global(String),
    GlobalMethod {
        global: String,
        method: String,
    },
    /// Linear or shared path rooted at parameter `param_idx` (e.g. `Draft<S>` or `Focus<S>`).
    ModelSlice {
        param_idx: u16,
        domain_id: DomainId,
        fields: Vec<String>,
        ty: Option<ModelType>,
        is_array_elem: bool,
    },
    /// Method reference on a `ModelSlice`: `(receiver, method_name)`.
    SliceMethod {
        slice: Box<SymVal>,
        method: String,
    },
    /// Fresh uncloned heap allocation created in this function (`{ ... }` or `[...]`) with identity `alloc_id`.
    FreshObject {
        alloc_id: usize,
        from_ordinary_call: bool,
    },
    /// `Fx` parameter (`param_idx`) or `fx.method`.
    FxOutlet,
    FxMethod(String),
    /// `Sub` parameter (`param_idx`) or `sub.method`.
    SubBuilder,
    SubMethod(String),
    /// `local({ ... })` transient state proxy or method.
    LocalTransient,
    /// Handler prop (`props.onAction`).
    HandlerProp(String),
    /// Port member (`MyPort.op`).
    PortMember {
        port_idx: usize,
        member_name: String,
    },
    /// Top-level `buffer(...)` workspace.
    Workspace(u16),
    /// Non-root JSX component `props` object (`param 0`), mapping each declared prop name to
    /// its resolved `SymVal` and any Domain-0 container `ModelPath`s implied by reading it.
    PropsDict {
        props: BTreeMap<String, (SymVal, Vec<ModelPath>)>,
        has_type_annot: bool,
    },
    /// JSX element node (`PUI330`: elements are not runtime values).
    JsxElement(usize),
    /// Named method on an arbitrary non-slice receiver (used to detect `.map(jsxCb)` / `.push(jsx)` `PUI330`).
    NamedMethod(String),
    /// CFG-joined set of possible `ModelSlice` targets (e.g., `let b = m.boxA; if (c) b = m.boxB;`).
    Union(Vec<SymVal>),
}

fn collect_model_slices_from_sym<'a>(val: &'a SymVal, out: &mut Vec<&'a SymVal>) {
    match val {
        SymVal::ModelSlice { .. } => out.push(val),
        SymVal::Union(items) => {
            for item in items {
                collect_model_slices_from_sym(item, out);
            }
        }
        _ => {}
    }
}

fn sym_has_any_model_slice(val: &SymVal) -> bool {
    let mut slices = Vec::new();
    collect_model_slices_from_sym(val, &mut slices);
    !slices.is_empty()
}

fn sym_has_linear_non_scalar_slice(val: &SymVal) -> bool {
    let mut slices = Vec::new();
    collect_model_slices_from_sym(val, &mut slices);
    slices.into_iter().any(|sl| match sl {
        SymVal::ModelSlice { ty, .. } => ty
            .as_ref()
            .is_none_or(|t| !t.is_scalar_or_string() && t.is_linear_heap()),
        _ => false,
    })
}

fn sym_has_nullable_model_slice(val: &SymVal) -> bool {
    let mut slices = Vec::new();
    collect_model_slices_from_sym(val, &mut slices);
    slices.into_iter().any(|sl| {
        matches!(
            sl,
            SymVal::ModelSlice {
                ty: Some(ModelType::Nullable(_)),
                ..
            }
        )
    })
}

fn compute_reachable_from_await(
    ops: &[crate::engine::compiler::model::ir::SpannedIrOp],
) -> Vec<bool> {
    let n = ops.len();
    let mut reached = vec![false; n];
    let mut queue = std::collections::VecDeque::new();
    for (i, sop) in ops.iter().enumerate() {
        if matches!(
            sop.op,
            IrOp::Bytecode(
                Instruction::Await | Instruction::ForAwaitOfStart | Instruction::ForAwaitOfNext
            )
        ) && i + 1 < n
            && !reached[i + 1]
        {
            reached[i + 1] = true;
            queue.push_back(i + 1);
        }
    }
    while let Some(pc) = queue.pop_front() {
        let mut push_succ = |t: usize| {
            if t < n && !reached[t] {
                reached[t] = true;
                queue.push_back(t);
            }
        };
        match ops[pc].op {
            IrOp::Bytecode(Instruction::Goto(t)) => {
                push_succ(t as usize);
            }
            IrOp::Bytecode(
                Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Catch(t),
            ) => {
                push_succ(t as usize);
                push_succ(pc + 1);
            }
            IrOp::Bytecode(Instruction::Return | Instruction::Throw) => {}
            _ => {
                push_succ(pc + 1);
            }
        }
    }
    reached
}

fn same_model_slice(a: &SymVal, b: &SymVal) -> bool {
    match (a, b) {
        (
            SymVal::ModelSlice {
                param_idx: pa,
                domain_id: da,
                fields: fa,
                is_array_elem: ea,
                ..
            },
            SymVal::ModelSlice {
                param_idx: pb,
                domain_id: db,
                fields: fb,
                is_array_elem: eb,
                ..
            },
        ) => pa == pb && da == db && fa == fb && ea == eb,
        _ => false,
    }
}

fn same_union_item(a: &SymVal, b: &SymVal) -> bool {
    match (a, b) {
        (SymVal::ModelSlice { .. }, SymVal::ModelSlice { .. }) => same_model_slice(a, b),
        (SymVal::Symbol(sa), SymVal::Symbol(sb)) => sa == sb,
        (SymVal::Workspace(wa), SymVal::Workspace(wb)) => wa == wb,
        (
            SymVal::SliceMethod {
                slice: sa,
                method: ma,
            },
            SymVal::SliceMethod {
                slice: sb,
                method: mb,
            },
        ) => ma == mb && same_union_item(sa, sb),
        _ => false,
    }
}

fn join_sym_val(old: SymVal, new_val: SymVal) -> SymVal {
    // Preserve identical non-slice stack operands across ternary / short-circuit joins
    // (e.g. `fluidLevel[i] = a ? 1 : 0`, `d.items.push(a ? x : y)`).
    match (&old, &new_val) {
        (SymVal::LocalTransient, SymVal::LocalTransient)
        | (SymVal::FxOutlet, SymVal::FxOutlet)
        | (SymVal::SubBuilder, SymVal::SubBuilder) => return old,
        (SymVal::FxMethod(a), SymVal::FxMethod(b))
        | (SymVal::SubMethod(a), SymVal::SubMethod(b))
        | (SymVal::HandlerProp(a), SymVal::HandlerProp(b))
        | (SymVal::Global(a), SymVal::Global(b))
        | (SymVal::NamedMethod(a), SymVal::NamedMethod(b))
            if a == b =>
        {
            return old;
        }
        (
            SymVal::GlobalMethod {
                global: ga,
                method: ma,
            },
            SymVal::GlobalMethod {
                global: gb,
                method: mb,
            },
        ) if ga == gb && ma == mb => return old,
        (
            SymVal::PortMember {
                port_idx: pa,
                member_name: ma,
            },
            SymVal::PortMember {
                port_idx: pb,
                member_name: mb,
            },
        ) if pa == pb && ma == mb => return old,
        (SymVal::SliceMethod { .. }, SymVal::SliceMethod { .. })
            if same_union_item(&old, &new_val) =>
        {
            return old;
        }
        _ => {}
    }
    let mut items: Vec<SymVal> = Vec::new();
    let mut has_unknown_or_other = false;
    let mut push_from = |v: &SymVal| match v {
        SymVal::ModelSlice { .. } | SymVal::Symbol(_) | SymVal::Workspace(_) => {
            if !items.iter().any(|s| same_union_item(s, v)) {
                items.push(v.clone());
            }
        }
        SymVal::Union(sub) => {
            for item in sub {
                if matches!(
                    item,
                    SymVal::ModelSlice { .. } | SymVal::Symbol(_) | SymVal::Workspace(_)
                ) && !items.iter().any(|s| same_union_item(s, item))
                {
                    items.push(item.clone());
                }
            }
        }
        SymVal::Scalar => {}
        _ => {
            has_unknown_or_other = true;
        }
    };
    push_from(&old);
    push_from(&new_val);
    let has_slices = items.iter().any(|v| matches!(v, SymVal::ModelSlice { .. }));
    let has_syms = items.iter().any(|v| matches!(v, SymVal::Symbol(_)));
    if has_syms && has_unknown_or_other {
        // Mixing a known symbol with an unknown callee must degrade to Unknown (opaque call guard)
        return SymVal::Unknown;
    }
    match items.len() {
        0 => {
            if has_unknown_or_other {
                SymVal::Unknown
            } else {
                new_val
            }
        }
        1 => items.into_iter().next().unwrap(),
        2..=12 => SymVal::Union(items),
        _ => {
            if has_slices
                && let Some(SymVal::ModelSlice {
                    param_idx,
                    domain_id,
                    ..
                }) = items
                    .iter()
                    .find(|v| matches!(v, SymVal::ModelSlice { .. }))
            {
                SymVal::ModelSlice {
                    param_idx: *param_idx,
                    domain_id: *domain_id,
                    fields: Vec::new(),
                    ty: None,
                    is_array_elem: false,
                }
            } else {
                SymVal::Unknown
            }
        }
    }
}

fn merge_stack_into(
    join_stacks: &mut BTreeMap<usize, Vec<SymVal>>,
    target: usize,
    stack: &[SymVal],
) {
    match join_stacks.get_mut(&target) {
        Some(existing) if existing.len() == stack.len() => {
            for (slot, incoming) in existing.iter_mut().zip(stack.iter()) {
                let prev = std::mem::replace(slot, SymVal::Unknown);
                *slot = join_sym_val(prev, incoming.clone());
            }
        }
        Some(_) => {}
        None => {
            join_stacks.insert(target, stack.to_vec());
        }
    }
}

#[derive(Clone, Debug)]
struct HelperCallEdgeArg {
    callee_param: usize,
    caller_param: usize,
    prefix: Vec<String>,
    is_array_elem: bool,
    arg_ty: Option<ModelType>,
}

#[derive(Clone, Debug)]
struct HelperCallEdge {
    callee_hid: usize,
    arg_maps: Vec<HelperCallEdgeArg>,
}

#[derive(Clone, Debug, Default)]
struct HelperScanOut {
    param_writes: Vec<BTreeSet<ModelPath>>,
    param_elem_domain_writes: Vec<Vec<(DomainId, ModelPath)>>,
    first_mutation_site: Option<(ModuleId, usize, String)>,
    uses_draft_array_methods: bool,
    may_write_unknown: bool,
    calls_sub_tx: Vec<(usize, usize, Vec<String>, bool)>,
    call_edges: Vec<HelperCallEdge>,
}

impl HelperScanOut {
    fn new(pcount: usize) -> Self {
        Self {
            param_writes: vec![BTreeSet::new(); pcount],
            param_elem_domain_writes: vec![Vec::new(); pcount],
            first_mutation_site: None,
            uses_draft_array_methods: false,
            may_write_unknown: false,
            calls_sub_tx: Vec::new(),
            call_edges: Vec::new(),
        }
    }
}

/// Compute all summaries and run static `D17`–`D19` dialect checks across the linked program.
pub(crate) fn compute_summaries(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    strict_mode: bool,
    allowed_capabilities: Option<&BTreeSet<String>>,
) -> ProgramSummaries {
    let mut ctx = SummaryAnalyzer {
        prog,
        layout,
        strict_mode,
        allowed_capabilities,
        required_capabilities: BTreeSet::new(),
        copying_array_ops: Vec::new(),
        share_pack_crossings: Vec::new(),
        ordinary_calls: Vec::new(),
        closure_env_stack: Vec::new(),
        active_helper_scan: None,
        active_tx_has_uncovered_calls: false,
        active_tx_write_sites: Vec::new(),
        active_tx_unclassified: Vec::new(),
        tx_called_helpers: BTreeSet::new(),
        scanned_handler_closures: BTreeSet::new(),
        pending_closure_call_args: None,
    };

    // Check port capabilities (`PUI620`)
    ctx.check_port_capabilities();

    // Check `init()` function for `PUI110` / `PUI111` / `PUI120` / `PUI214`
    if let Some(ResolvedSymbol::Helper(init_hid)) = ctx.prog.app.as_ref().and_then(|a| a.init_sym) {
        ctx.check_init_fn(init_hid);
    }

    // 1. Helper summaries & call-graph purity (exempting `ModuleRole::Ordinary` from `PUI301`!)
    let helpers = ctx.compute_helper_summaries();

    // 2. Transaction write/read summaries, `TxPlan`s & `PUI2xx` checks (`Implementation §2.5`, `§2.12`)
    let (txs, tx_plans) = ctx.compute_tx_summaries(&helpers);

    // 3. Component view summaries & `PUI3xx` / `PUI4xx` / `PUI620` checks
    let mut readers = Vec::new();
    let mut components = Vec::with_capacity(ctx.prog.components.len());
    for cid in 0..ctx.prog.components.len() {
        if ctx.prog.reachable_components.contains(&cid) {
            let cs = ctx.analyze_component_view(&helpers, cid, &mut readers);
            components.push(cs);
        } else {
            components.push(ComponentSummary {
                comp_id: cid,
                reader_ids: Vec::new(),
                child_components: BTreeSet::new(),
                local_fields: Vec::new(),
                derived_val_slots: 0,
            });
        }
    }

    // 4. Subscriptions summary & `PUI610` check
    let mut subscription_reader_id = None;
    if let Some(ResolvedSymbol::Helper(sub_hid)) =
        ctx.prog.app.as_ref().and_then(|a| a.subscriptions_sym)
    {
        subscription_reader_id =
            Some(ctx.analyze_subscriptions_fn(&helpers, sub_hid, &mut readers));
    }

    // Close `tx_called_helpers` transitively over helper-to-helper calls
    let mut worklist: Vec<usize> = ctx.tx_called_helpers.iter().copied().collect();
    while let Some(hid) = worklist.pop() {
        if let Some(hs) = helpers.get(hid) {
            for &callee in &hs.called_helpers {
                if ctx.prog.helpers[callee].role == ModuleRole::App
                    && ctx.tx_called_helpers.insert(callee)
                {
                    worklist.push(callee);
                }
            }
        }
    }

    ProgramSummaries {
        helpers,
        txs,
        components,
        readers,
        subscription_reader_id,
        required_capabilities: ctx.required_capabilities,
        copying_array_ops: ctx.copying_array_ops,
        share_pack_crossings: ctx.share_pack_crossings,
        ordinary_calls: ctx.ordinary_calls,
        tx_plans,
        tx_called_helpers: ctx.tx_called_helpers,
    }
}

pub(crate) fn resolve_tx_slice_type(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    tx_idx: usize,
) -> (DomainId, Option<ModelType>) {
    let tx = &prog.txs[tx_idx];
    if let Some((_, _, p0_ty)) = prog.modules[tx.module_id]
        .tree
        .ui_meta
        .param_types
        .iter()
        .find(|(fid, pidx, _)| *fid == tx.body_fn_id && *pidx == 0)
        && let Some(mty) = resolve_type_for_hint(prog, layout, tx.module_id, p0_ty)
    {
        if Some(&mty) == layout.root_type.as_ref() {
            return (0, Some(mty));
        }
        if let Some(&dom_id) = layout.elem_type_to_domain.get(&mty) {
            return (dom_id, Some(mty));
        }
        return (0, Some(mty));
    }
    (0, layout.root_type.clone())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanRole {
    Init,
    Helper,
    Tx { tx_idx: usize },
    View { comp_id: usize },
    EventHandler { comp_id: usize },
    Subscriptions,
}

struct SummaryAnalyzer<'a> {
    prog: &'a mut LinkedProgram,
    layout: &'a ModelLayout,
    strict_mode: bool,
    allowed_capabilities: Option<&'a BTreeSet<String>>,
    required_capabilities: BTreeSet<String>,
    copying_array_ops: Vec<CopyingArrayOpRecord>,
    share_pack_crossings: Vec<CrossingReportEntry>,
    ordinary_calls: Vec<OrdinaryCallReportEntry>,
    closure_env_stack: Vec<BTreeMap<u16, SymVal>>,
    active_helper_scan: Option<HelperScanOut>,
    active_tx_has_uncovered_calls: bool,
    active_tx_write_sites: Vec<TxWriteSite>,
    active_tx_unclassified: Vec<UnclassifiedDraftUse>,
    tx_called_helpers: BTreeSet<usize>,
    scanned_handler_closures: BTreeSet<(ModuleId, FunctionId)>,
    pending_closure_call_args: Option<Vec<SymVal>>,
}

impl<'a> SummaryAnalyzer<'a> {
    fn lookup_op_range(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        op_idx: usize,
    ) -> Option<Range<usize>> {
        self.prog.modules[mod_id]
            .tree
            .ui_meta
            .find_expr_range_for_op(fn_id, op_idx)
            .map(|r| r.op_start..r.op_end)
    }

    fn infer_helper_return_scalar_kind(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
    ) -> Option<HelperScalarKind> {
        let tree = &self.prog.modules[mod_id].tree;
        if let Some((_, rty)) = tree.ui_meta.return_types.iter().find(|(f, _)| *f == fn_id) {
            return match resolve_type_for_hint(self.prog, self.layout, mod_id, rty)? {
                ModelType::Number => Some(HelperScalarKind::Number),
                ModelType::Boolean => Some(HelperScalarKind::Boolean),
                ModelType::String | ModelType::StringEnum(_) => Some(HelperScalarKind::String),
                _ => None,
            };
        }

        let func = &tree.functions[fn_id];
        let ops = &func.ops;
        if ops.is_empty() {
            return None;
        }
        let classify_producer = |prod_idx: usize| -> Option<HelperScalarKind> {
            let mut p = prod_idx + 1;
            while p > 0
                && matches!(
                    ops[p - 1].op,
                    IrOp::UiMark(_)
                        | IrOp::LeaveScope(_)
                        | IrOp::EnterScope(_)
                        | IrOp::Bytecode(
                            Instruction::CloseLocal(_) | Instruction::SetName(_) | Instruction::Dup
                        )
                )
            {
                p -= 1;
            }
            if p == 0 {
                return None;
            }
            let at = p - 1;
            match &ops[at].op {
                IrOp::Bytecode(
                    Instruction::PushTrue
                    | Instruction::PushFalse
                    | Instruction::Not
                    | Instruction::StrictEq
                    | Instruction::StrictNeq
                    | Instruction::Eq
                    | Instruction::Neq
                    | Instruction::Lt
                    | Instruction::Lte
                    | Instruction::Gt
                    | Instruction::Gte
                    | Instruction::IsUndefinedOrNull,
                ) => Some(HelperScalarKind::Boolean),
                IrOp::TemplateCall { .. } => Some(HelperScalarKind::String),
                IrOp::PushConstant(kc) | IrOp::Bytecode(Instruction::PushConst(kc)) => {
                    match func.constants.get(*kc as usize)? {
                        IrConstant::Primitive(crate::engine::value::PrimitiveValue::String(_))
                        | IrConstant::AtomString(_) => Some(HelperScalarKind::String),
                        IrConstant::Primitive(
                            crate::engine::value::PrimitiveValue::Int(_)
                            | crate::engine::value::PrimitiveValue::Float(_),
                        ) => Some(HelperScalarKind::Number),
                        _ => None,
                    }
                }
                IrOp::Bytecode(
                    Instruction::PushI32(_)
                    | Instruction::Sub
                    | Instruction::Mul
                    | Instruction::Div
                    | Instruction::Mod
                    | Instruction::Pow
                    | Instruction::Neg
                    | Instruction::Plus
                    | Instruction::BitAnd
                    | Instruction::BitOr
                    | Instruction::BitXor
                    | Instruction::BitNot
                    | Instruction::Shl
                    | Instruction::Sar
                    | Instruction::Shr,
                ) => Some(HelperScalarKind::Number),
                IrOp::Bytecode(Instruction::CallMethod(_)) => {
                    let er = tree.ui_meta.find_expr_range_for_op(fn_id, at)?;
                    let mut mp = er.split_op;
                    while mp > er.op_start && matches!(ops[mp - 1].op, IrOp::UiMark(_)) {
                        mp -= 1;
                    }
                    if mp <= er.op_start {
                        return None;
                    }
                    let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[mp - 1].op else {
                        return None;
                    };
                    let mname = ir_const_string(func, kc)?;
                    match mname.as_str() {
                        "includes" | "startsWith" | "endsWith" | "isFinite" | "isInteger"
                        | "isNaN" | "isSafeInteger" => Some(HelperScalarKind::Boolean),
                        "slice" | "substring" | "trim" | "trimStart" | "trimEnd"
                        | "toLowerCase" | "toUpperCase" | "charAt" => {
                            Some(HelperScalarKind::String)
                        }
                        _ if is_pure_total_method_name(&mname) => Some(HelperScalarKind::Number),
                        _ => None,
                    }
                }
                IrOp::Bytecode(Instruction::Call(_)) => {
                    let er = tree.ui_meta.find_expr_range_for_op(fn_id, at)?;
                    let mut cp = er.op_start;
                    while cp < er.split_op && matches!(ops[cp].op, IrOp::UiMark(_)) {
                        cp += 1;
                    }
                    if cp >= er.split_op {
                        return None;
                    }
                    let IrOp::Bytecode(
                        Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                    ) = ops[cp].op
                    else {
                        return None;
                    };
                    match self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)? {
                        ResolvedSymbol::Intrinsic(
                            IntrinsicKind::Includes | IntrinsicKind::Some | IntrinsicKind::Every,
                        ) => Some(HelperScalarKind::Boolean),
                        ResolvedSymbol::Intrinsic(
                            IntrinsicKind::Count
                            | IntrinsicKind::Sum
                            | IntrinsicKind::Min
                            | IntrinsicKind::Max
                            | IntrinsicKind::IndexOf
                            | IntrinsicKind::FindIndex,
                        ) => Some(HelperScalarKind::Number),
                        _ => None,
                    }
                }
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    let fname = ir_const_string(func, *kc)?;
                    if fname == "length" {
                        Some(HelperScalarKind::Number)
                    } else {
                        let mut uniq: Option<HelperScalarKind> = None;
                        for st in &self.layout.structs {
                            for f in &st.fields {
                                if f.name == fname {
                                    let fk = match f.ty {
                                        ModelType::Number => HelperScalarKind::Number,
                                        ModelType::Boolean => HelperScalarKind::Boolean,
                                        ModelType::String | ModelType::StringEnum(_) => {
                                            HelperScalarKind::String
                                        }
                                        _ => return None,
                                    };
                                    if let Some(prev_fk) = uniq {
                                        if prev_fk != fk {
                                            return None;
                                        }
                                    } else {
                                        uniq = Some(fk);
                                    }
                                }
                            }
                        }
                        uniq
                    }
                }
                _ => None,
            }
        };

        let mut agreed: Option<HelperScalarKind> = None;
        for (idx, sop) in ops.iter().enumerate() {
            if !matches!(sop.op, IrOp::Bytecode(Instruction::Return)) {
                continue;
            }
            if idx >= 2
                && matches!(ops[idx - 1].op, IrOp::Bytecode(Instruction::Undefined))
                && matches!(ops[idx - 2].op, IrOp::Bytecode(Instruction::Return))
            {
                continue;
            }
            if idx == 0 {
                return None;
            }
            let kind = classify_producer(idx - 1)?;
            if let Some(prev_kind) = agreed {
                if prev_kind != kind {
                    return None;
                }
            } else {
                agreed = Some(kind);
            }
            // Also verify any short-circuit / ternary jump targeting `idx` (`Return`) agrees on `kind`!
            for (j_idx, jsop) in ops.iter().enumerate().take(idx) {
                if let IrOp::Bytecode(
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
                ) = jsop.op
                    && t as usize == idx
                    && (j_idx == 0 || classify_producer(j_idx - 1) != Some(kind))
                {
                    return None;
                }
            }
        }
        agreed
    }

    fn is_helper_directly_total(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        role: ModuleRole,
    ) -> bool {
        if !matches!(role, ModuleRole::App | ModuleRole::Ordinary) {
            return false;
        }
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        if func.execution_kind != BytecodeFunctionKind::Normal {
            return false;
        }
        let nullable_fields: BTreeSet<&str> = self
            .layout
            .structs
            .iter()
            .flat_map(|s| s.fields.iter())
            .filter_map(|f| {
                if matches!(f.ty, ModelType::Nullable(_)) {
                    Some(f.name.as_str())
                } else {
                    None
                }
            })
            .collect();

        let ops = &func.ops;
        let mut saw_nullable_field_unguarded = false;
        for (idx, sop) in ops.iter().enumerate() {
            match &sop.op {
                IrOp::Bytecode(
                    Instruction::Throw
                    | Instruction::GetArrayEl
                    | Instruction::GetArrayEl2
                    | Instruction::PutArrayEl
                    | Instruction::PutField(_)
                    | Instruction::PutVar(_)
                    | Instruction::PutVarInit(_)
                    | Instruction::PutVarRef(_)
                    | Instruction::PutVarRefCheck(_)
                    | Instruction::SetVarRef(_)
                    | Instruction::Delete
                    | Instruction::DeleteVar(_)
                    | Instruction::ForInStart
                    | Instruction::ForOfStart
                    | Instruction::ForAwaitOfStart
                    | Instruction::ForAwaitOfNext
                    | Instruction::Await
                    | Instruction::Construct(_),
                ) => return false,
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    if let Some(fnm) = ir_const_string(func, *kc) {
                        if saw_nullable_field_unguarded {
                            return false;
                        }
                        if nullable_fields.contains(fnm.as_str()) {
                            saw_nullable_field_unguarded = true;
                        }
                    } else {
                        return false;
                    }
                }
                IrOp::Bytecode(
                    Instruction::IsUndefinedOrNull
                    | Instruction::StrictEq
                    | Instruction::StrictNeq
                    | Instruction::Eq
                    | Instruction::Neq
                    | Instruction::Not,
                ) => {
                    saw_nullable_field_unguarded = false;
                }
                IrOp::Bytecode(Instruction::Call(_)) => {
                    saw_nullable_field_unguarded = false;
                    let Some(er) = self.prog.modules[mod_id]
                        .tree
                        .ui_meta
                        .find_expr_range_for_op(fn_id, idx)
                    else {
                        return false;
                    };
                    let mut cp = er.op_start;
                    while cp < er.split_op && matches!(ops[cp].op, IrOp::UiMark(_)) {
                        cp += 1;
                    }
                    if cp >= er.split_op {
                        return false;
                    }
                    let IrOp::Bytecode(
                        Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                    ) = ops[cp].op
                    else {
                        return false;
                    };
                    match self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv) {
                        Some(
                            ResolvedSymbol::Helper(_)
                            | ResolvedSymbol::Intrinsic(
                                IntrinsicKind::Count
                                | IntrinsicKind::Sum
                                | IntrinsicKind::Min
                                | IntrinsicKind::Max
                                | IntrinsicKind::Includes
                                | IntrinsicKind::IndexOf
                                | IntrinsicKind::Some
                                | IntrinsicKind::Every
                                | IntrinsicKind::FindIndex
                                | IntrinsicKind::Reduce,
                            ),
                        ) => {}
                        _ => return false,
                    }
                }
                IrOp::Bytecode(Instruction::CallMethod(_)) => {
                    saw_nullable_field_unguarded = false;
                    let Some(er) = self.prog.modules[mod_id]
                        .tree
                        .ui_meta
                        .find_expr_range_for_op(fn_id, idx)
                    else {
                        return false;
                    };
                    let mut mp = er.split_op;
                    while mp > er.op_start && matches!(ops[mp - 1].op, IrOp::UiMark(_)) {
                        mp -= 1;
                    }
                    if mp <= er.op_start {
                        return false;
                    }
                    let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[mp - 1].op else {
                        return false;
                    };
                    let Some(mname) = ir_const_string(func, kc) else {
                        return false;
                    };
                    if !is_pure_total_method_name(&mname) {
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    }
    fn check_port_capabilities(&mut self) {
        let ports: Vec<(ModuleId, Span, String)> = self
            .prog
            .ports
            .iter()
            .map(|p| (p.module_id, p.span, p.capability.clone()))
            .collect();
        for (mod_id, sp, cap) in ports {
            self.required_capabilities.insert(cap.clone());
            if let Some(allowed) = self.allowed_capabilities
                && !allowed.contains(&cap)
            {
                let usp = self.prog.span_of(mod_id, sp);
                self.prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI620",
                    self.strict_mode,
                    usp,
                    format!("Target profile does not provide required port capability `{cap}`."),
                    format!("Add `\"{cap}\"` to allowed host capabilities or remove the port."),
                ));
            }
        }
    }

    fn record_capability(&mut self, mod_id: ModuleId, span: Span, cap: &str) {
        self.required_capabilities.insert(cap.to_owned());
        if let Some(allowed) = self.allowed_capabilities
            && !allowed.contains(cap)
        {
            let usp = self.prog.span_of(mod_id, span);
            self.prog.diagnostics.push(UiDiagnostic::for_code(
                "PUI620",
                self.strict_mode,
                usp,
                format!("Target profile does not provide required capability `{cap}`."),
                format!("Declare `\"{cap}\"` in target capabilities."),
            ));
        }
    }

    fn check_init_fn(&mut self, init_hid: usize) {
        let h = self.prog.helpers[init_hid].clone();
        if h.role != ModuleRole::App {
            return;
        }
        let mut dummy_reads = Vec::new();
        let mut dummy_bufs = BTreeSet::new();
        let mut dummy_impure = None;
        let mut dummy_writes = (BTreeSet::new(), BTreeSet::new(), Vec::new());
        let mut dummy_comps = BTreeSet::new();
        let mut dummy_locals = Vec::new();
        let mut dummy_vals = 0usize;
        self.scan_function_ir(
            h.module_id,
            h.fn_id,
            &h.local_name,
            ScanRole::Init,
            0,
            None,
            &[],
            &mut dummy_reads,
            &mut dummy_bufs,
            &mut dummy_impure,
            &mut dummy_writes,
            &mut dummy_comps,
            &mut dummy_locals,
            &mut dummy_vals,
        );
    }

    fn compute_helper_summaries(&mut self) -> Vec<HelperSummary> {
        let count = self.prog.helpers.len();
        let mut summaries: Vec<HelperSummary> = (0..count)
            .map(|hid| {
                let h = &self.prog.helpers[hid];
                let pcount = self.prog.modules[h.module_id].tree.functions[h.fn_id]
                    .parameters
                    .len();
                HelperSummary {
                    helper_id: hid,
                    param_reads: vec![BTreeSet::new(); pcount],
                    param_writes: vec![BTreeSet::new(); pcount],
                    param_elem_domain_writes: vec![Vec::new(); pcount],
                    buffer_reads: BTreeSet::new(),
                    buffer_writes: BTreeSet::new(),
                    calls_sub_tx: Vec::new(),
                    first_mutation_site: None,
                    uses_draft_array_methods: false,
                    called_helpers: BTreeSet::new(),
                    may_write_unknown: false,
                    is_pure: true,
                    impure_site: None,
                    return_scalar_kind: self.infer_helper_return_scalar_kind(h.module_id, h.fn_id),
                    is_total_for_handler_hoist: self.is_helper_directly_total(
                        h.module_id,
                        h.fn_id,
                        h.role,
                    ),
                }
            })
            .collect();

        // Direct pass on `App` and `Framework` helpers (`ModuleRole::Ordinary` is pure by promise — `D18`!)
        let mut helper_callees: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count];
        let mut helper_call_edges: Vec<Vec<HelperCallEdge>> = vec![Vec::new(); count];
        for hid in 0..count {
            let h = self.prog.helpers[hid].clone();
            if !self.prog.reachable_helpers.contains(&hid) || h.role == ModuleRole::Ordinary {
                continue;
            }
            let pcount = summaries[hid].param_reads.len();
            let mut preads = vec![BTreeSet::new(); pcount];
            let mut bufs = BTreeSet::new();
            let mut impure = None;
            let mut dummy_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
            let mut dummy_c = BTreeSet::new();
            let mut dummy_l = Vec::new();
            let mut dummy_v = 0usize;

            // Only perform dialect checks on `ModuleRole::App`
            if h.role == ModuleRole::App {
                self.active_helper_scan = Some(HelperScanOut::new(pcount));
                self.scan_function_ir(
                    h.module_id,
                    h.fn_id,
                    &h.local_name,
                    ScanRole::Helper,
                    0,
                    self.layout.root_type.clone(),
                    &[],
                    &mut preads,
                    &mut bufs,
                    &mut impure,
                    &mut dummy_w,
                    &mut dummy_c,
                    &mut dummy_l,
                    &mut dummy_v,
                );
                if let Some(out) = self.active_helper_scan.take() {
                    summaries[hid].param_writes = out.param_writes;
                    summaries[hid].param_elem_domain_writes = out.param_elem_domain_writes;
                    summaries[hid].first_mutation_site = out.first_mutation_site;
                    summaries[hid].uses_draft_array_methods = out.uses_draft_array_methods;
                    summaries[hid].may_write_unknown = out.may_write_unknown;
                    summaries[hid].calls_sub_tx = out.calls_sub_tx;
                    helper_call_edges[hid] = out.call_edges;
                }
            }

            // Record helper-to-helper call edges for transitive purity & buffer propagation
            {
                let func = &self.prog.modules[h.module_id].tree.functions[h.fn_id];
                for sop in &func.ops {
                    if let IrOp::Bytecode(
                        Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                    ) = sop.op
                        && let Some(ResolvedSymbol::Helper(target_hid)) = self
                            .prog
                            .resolve_fn_closure_symbol(h.module_id, h.fn_id, cv)
                    {
                        helper_callees[hid].insert(target_hid);
                    }
                }
            }

            let mut buf_writes = BTreeSet::new();
            for mp in dummy_w.0.iter().chain(dummy_w.1.iter()) {
                if let ModelPath::Buffer(bid) = mp {
                    buf_writes.insert(*bid);
                }
            }
            summaries[hid].param_reads = preads;
            summaries[hid].buffer_reads = bufs;
            summaries[hid].buffer_writes = buf_writes;
            summaries[hid].called_helpers = helper_callees[hid].clone();
            if let Some(site) = impure {
                summaries[hid].is_pure = false;
                summaries[hid].impure_site = Some(site);
            }
            if !summaries[hid].is_pure
                || summaries[hid].first_mutation_site.is_some()
                || summaries[hid].may_write_unknown
                || !summaries[hid].calls_sub_tx.is_empty()
                || !summaries[hid].buffer_writes.is_empty()
                || summaries[hid].param_writes.iter().any(|w| !w.is_empty())
            {
                summaries[hid].is_total_for_handler_hoist = false;
            }
        }

        // Propagate impurity, totality, buffer reads/writes, `param_reads`, `param_writes`,
        // `param_elem_domain_writes`, and `calls_sub_tx` transitively across `App` helper call graph!
        for _ in 0..(count + 2) {
            let mut changed = false;
            for hid in 0..count {
                for &callee in &helper_callees[hid] {
                    if !summaries[callee].is_pure && summaries[hid].is_pure {
                        summaries[hid].is_pure = false;
                        summaries[hid].impure_site = summaries[callee].impure_site.clone();
                        summaries[hid].is_total_for_handler_hoist = false;
                        changed = true;
                    }
                    if !summaries[callee].is_total_for_handler_hoist
                        && summaries[hid].is_total_for_handler_hoist
                    {
                        summaries[hid].is_total_for_handler_hoist = false;
                        changed = true;
                    }
                    if summaries[callee].may_write_unknown && !summaries[hid].may_write_unknown {
                        summaries[hid].may_write_unknown = true;
                        changed = true;
                    }
                    if summaries[callee].first_mutation_site.is_some()
                        && summaries[hid].first_mutation_site.is_none()
                    {
                        summaries[hid].first_mutation_site =
                            summaries[callee].first_mutation_site.clone();
                        changed = true;
                    }
                    let callee_br: Vec<u16> =
                        summaries[callee].buffer_reads.iter().copied().collect();
                    for br in callee_br {
                        if summaries[hid].buffer_reads.insert(br) {
                            changed = true;
                        }
                    }
                    let callee_bw: Vec<u16> =
                        summaries[callee].buffer_writes.iter().copied().collect();
                    for bw in callee_bw {
                        if summaries[hid].buffer_writes.insert(bw) {
                            changed = true;
                        }
                    }
                }

                let edges = helper_call_edges[hid].clone();
                for edge in edges {
                    let callee = edge.callee_hid;
                    if callee >= count {
                        continue;
                    }
                    for am in &edge.arg_maps {
                        let caller_pi = am.caller_param;
                        let callee_pi = am.callee_param;
                        if caller_pi >= summaries[hid].param_reads.len()
                            || callee_pi >= summaries[callee].param_reads.len()
                        {
                            continue;
                        }
                        // 1. Propagate `param_reads`
                        let c_reads: Vec<ModelPath> = summaries[callee].param_reads[callee_pi]
                            .iter()
                            .cloned()
                            .collect();
                        for rp in c_reads {
                            let mapped = if am.is_array_elem {
                                ModelPath::ArrayElements(am.prefix.clone())
                            } else {
                                prefix_model_path(&am.prefix, &rp)
                            };
                            if summaries[hid].param_reads[caller_pi].insert(mapped) {
                                changed = true;
                            }
                        }
                        // 2. Propagate `param_writes`
                        let c_writes: Vec<ModelPath> = summaries[callee].param_writes[callee_pi]
                            .iter()
                            .cloned()
                            .collect();
                        for wp in &c_writes {
                            let mapped = if am.is_array_elem {
                                ModelPath::ArrayElements(am.prefix.clone())
                            } else {
                                prefix_model_path(&am.prefix, wp)
                            };
                            if summaries[hid].param_writes[caller_pi].insert(mapped) {
                                changed = true;
                            }
                            if am.is_array_elem
                                && let Some(ref aty) = am.arg_ty
                                && let Some(&edom) = self.layout.elem_type_to_domain.get(aty)
                            {
                                let pair = (edom, wp.clone());
                                if !summaries[hid].param_elem_domain_writes[caller_pi]
                                    .contains(&pair)
                                {
                                    summaries[hid].param_elem_domain_writes[caller_pi].push(pair);
                                    changed = true;
                                }
                            }
                        }
                        // 3. Propagate `param_elem_domain_writes`
                        let c_ew: Vec<(DomainId, ModelPath)> =
                            summaries[callee].param_elem_domain_writes[callee_pi].clone();
                        for pair in c_ew {
                            if !summaries[hid].param_elem_domain_writes[caller_pi].contains(&pair) {
                                summaries[hid].param_elem_domain_writes[caller_pi].push(pair);
                                changed = true;
                            }
                        }
                        // 4. Propagate `calls_sub_tx`
                        let c_subtx: Vec<(usize, usize, Vec<String>, bool)> =
                            summaries[callee].calls_sub_tx.clone();
                        for (c_pi, sub_tid, sub_fields, sub_is_elem) in c_subtx {
                            if c_pi == callee_pi {
                                let mut full_fields = am.prefix.clone();
                                full_fields.extend(sub_fields);
                                let entry = (
                                    caller_pi,
                                    sub_tid,
                                    full_fields,
                                    am.is_array_elem || sub_is_elem,
                                );
                                if !summaries[hid].calls_sub_tx.contains(&entry) {
                                    summaries[hid].calls_sub_tx.push(entry);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        summaries
    }

    fn compute_tx_summaries(
        &mut self,
        helpers: &[HelperSummary],
    ) -> (Vec<TxWriteSummary>, Vec<TxPlan>) {
        let tx_count = self.prog.txs.len();
        let mut summaries = Vec::with_capacity(tx_count);
        let mut tx_plans = Vec::with_capacity(tx_count);
        type SubTxEdge = (usize, Vec<String>, bool, usize);
        let mut sub_tx_calls: Vec<Vec<SubTxEdge>> = vec![Vec::new(); tx_count];

        #[allow(clippy::needless_range_loop)]
        for tid in 0..tx_count {
            let tx = self.prog.txs[tid].clone();
            let (dom_id, slice_ty) = resolve_tx_slice_type(self.prog, self.layout, tid);

            // Check `PUI211` (async / generator)
            let exec_kind =
                self.prog.modules[tx.module_id].tree.functions[tx.body_fn_id].execution_kind;
            if exec_kind != BytecodeFunctionKind::Normal {
                let sp = self.prog.span_of(tx.module_id, tx.span);
                self.prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI211",
                    self.strict_mode,
                    sp,
                    format!(
                        "Transaction `{}` cannot be `async` or a generator.",
                        tx.local_name
                    ),
                    "Execute synchronous state transitions in `tx` and issue asynchronous work via `fx.request(...)`.",
                ));
            }

            // Check `PUI220` / `PUI221` on formal parameters `1..` (excluding `: Fx`)
            // `PUI220` / `PUI221` withdrawn (`D20`): transaction arguments may be any value.
            let _ = &tx.body_fn_id;

            let mut preads = vec![BTreeSet::new(); 1];
            let mut bufs = BTreeSet::new();
            let mut impure = None;
            let mut dummy_writes = (BTreeSet::new(), BTreeSet::new(), Vec::new());
            let mut dummy_c = BTreeSet::new();
            let mut dummy_l = Vec::new();
            let mut dummy_v = 0usize;

            let diag_start = self.prog.diagnostics.len();
            self.active_tx_has_uncovered_calls = false;
            self.active_tx_write_sites.clear();
            self.active_tx_unclassified.clear();
            let composed = self.scan_function_ir(
                tx.module_id,
                tx.body_fn_id,
                &tx.local_name,
                ScanRole::Tx { tx_idx: tid },
                dom_id,
                slice_ty.clone(),
                helpers,
                &mut preads,
                &mut bufs,
                &mut impure,
                &mut dummy_writes,
                &mut dummy_c,
                &mut dummy_l,
                &mut dummy_v,
            );
            sub_tx_calls[tid] = composed;

            // `Implementation §2.5`, `§2.12`: decide `InPlace` vs `CopyFallback` once during planning.
            let mut fallback_reasons: Vec<String> = self.prog.diagnostics[diag_start..]
                .iter()
                .filter(|d| {
                    d.kind == crate::engine::compiler::ui::diag::UiDiagnosticKind::Finding
                        && matches!(
                            d.code.as_str(),
                            "PUI210" | "PUI212" | "PUI213" | "PUI110" | "PUI111" | "PUI120"
                        )
                })
                .map(|d| format!("{}: {}", d.code, d.message))
                .collect();
            let unclassified_uses = std::mem::take(&mut self.active_tx_unclassified);
            for u in &unclassified_uses {
                fallback_reasons.push(u.reason.clone());
            }
            let execution_mode = if fallback_reasons.is_empty() {
                TxExecutionMode::InPlace
            } else {
                TxExecutionMode::CopyFallback {
                    reasons: fallback_reasons,
                }
            };

            // `PUI214` withdrawn (`D8`/`D20`): effects, `Date.now()`, and `Math.random()` are allowed in transactions.
            let _ = impure;

            let mut reads = preads.into_iter().next().unwrap_or_default();
            for b in bufs {
                reads.insert(ModelPath::Buffer(b));
            }

            let tx_plan = TxPlan {
                tx_id: tid,
                name: tx.local_name.clone(),
                module_id: tx.module_id,
                body_fn_id: tx.body_fn_id,
                domain_id: dom_id,
                write_sites: std::mem::take(&mut self.active_tx_write_sites),
                unclassified_uses,
                execution_mode,
            };
            // Write sets are derived strictly from `TxPlan::write_sites` (`Implementation §2.12`).
            let (unconditional_writes, conditional_writes, element_domain_writes) =
                tx_plan.derive_write_sets();

            tx_plans.push(tx_plan);
            summaries.push(TxWriteSummary {
                tx_id: tid,
                domain_id: dom_id,
                slice_type: slice_ty,
                unconditional_writes,
                conditional_writes,
                element_domain_writes,
                reads,
                has_uncovered_calls: self.active_tx_has_uncovered_calls,
            });
        }

        // Propagate sub-transaction writes into each caller's `TxPlan::write_sites` and re-derive write sets!
        for _ in 0..tx_count + 1 {
            let mut changed = false;
            #[allow(clippy::needless_range_loop)]
            for tid in 0..tx_count {
                let edges = sub_tx_calls[tid].clone();
                let mut plan_mutated = false;
                for (sub_tid, prefix, is_array_elem, site_idx) in edges {
                    let sub_dom = summaries[sub_tid].domain_id;
                    let sub_w: Vec<ModelPath> =
                        summaries[sub_tid].all_writes().into_iter().collect();
                    let sub_ew: Vec<(DomainId, ModelPath)> =
                        summaries[sub_tid].element_domain_writes.clone();
                    if let Some(site) = tx_plans[tid].write_sites.get_mut(site_idx) {
                        for wp in sub_w {
                            if is_array_elem {
                                let arr_mp = ModelPath::ArrayElements(prefix.clone());
                                if !site.paths.contains(&arr_mp) {
                                    site.paths.push(arr_mp);
                                    plan_mutated = true;
                                }
                                if sub_dom > 0 {
                                    let pair = (sub_dom, wp.clone());
                                    if !site.elem_domain_writes.contains(&pair) {
                                        site.elem_domain_writes.push(pair);
                                        plan_mutated = true;
                                    }
                                }
                            } else {
                                let prefixed = prefix_model_path(&prefix, &wp);
                                if !site.paths.contains(&prefixed) {
                                    site.paths.push(prefixed);
                                    plan_mutated = true;
                                }
                            }
                        }
                        for pair in sub_ew {
                            if !site.elem_domain_writes.contains(&pair) {
                                site.elem_domain_writes.push(pair);
                                plan_mutated = true;
                            }
                        }
                    }
                }
                if plan_mutated {
                    let (u, c, e) = tx_plans[tid].derive_write_sets();
                    if summaries[tid].unconditional_writes != u
                        || summaries[tid].conditional_writes != c
                        || summaries[tid].element_domain_writes != e
                    {
                        summaries[tid].unconditional_writes = u;
                        summaries[tid].conditional_writes = c;
                        summaries[tid].element_domain_writes = e;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        (summaries, tx_plans)
    }

    fn analyze_component_view(
        &mut self,
        helpers: &[HelperSummary],
        comp_id: usize,
        readers: &mut Vec<ReaderSite>,
    ) -> ComponentSummary {
        let comp = self.prog.components[comp_id].clone();
        let is_root_view = self.prog.app.as_ref().and_then(|a| a.view_sym)
            == Some(ResolvedSymbol::Component(comp_id));
        let root_slice = if is_root_view {
            self.layout.root_type.clone()
        } else {
            self.infer_component_param0_model_type(comp.module_id, comp.fn_id)
        };

        let mut preads = vec![BTreeSet::new(); 1];
        let mut bufs = BTreeSet::new();
        let mut impure = None;
        let mut dummy_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
        let mut child_components = BTreeSet::new();
        let mut local_fields = Vec::new();
        let mut derived_val_slots = 0usize;

        if comp.role == ModuleRole::App {
            let exec_kind =
                self.prog.modules[comp.module_id].tree.functions[comp.fn_id].execution_kind;
            if exec_kind != BytecodeFunctionKind::Normal {
                let sp = self.prog.span_of(comp.module_id, comp.span);
                self.prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI301",
                    self.strict_mode,
                    sp,
                    format!(
                        "View component `{}` must be a synchronous pure function.",
                        comp.local_name
                    ),
                    "Remove `async` / generator modifiers from view components.",
                ));
            }
        }

        self.scan_function_ir(
            comp.module_id,
            comp.fn_id,
            &comp.local_name,
            ScanRole::View { comp_id },
            0,
            root_slice,
            helpers,
            &mut preads,
            &mut bufs,
            &mut impure,
            &mut dummy_w,
            &mut child_components,
            &mut local_fields,
            &mut derived_val_slots,
        );

        if comp.role == ModuleRole::App
            && let Some((imod, ioff, reason)) = impure
        {
            let sp = self.prog.span_at_offset(imod, ioff);
            self.prog.diagnostics.push(UiDiagnostic::note(
                "PUI301",
                sp,
                format!(
                    "View `{}` reads state the framework does not track ({reason}); this part of the interface will not update when it changes.",
                    comp.local_name
                ),
                "Keep state the interface follows in `Model`, `local(...)`, or `buffer(...)`, or connect external sources via `sub.listen(...)`.",
            ));
        }

        let mut all_paths = preads.into_iter().next().unwrap_or_default();
        for b in bufs {
            all_paths.insert(ModelPath::Buffer(b));
        }

        // Create fine-grained reader sites (one per path read by this component so distinct fields
        // read by different bindings get distinct dirty bits!)
        let mut reader_ids = Vec::new();
        if all_paths.is_empty() && is_root_view {
            let rid = readers.len();
            readers.push(ReaderSite {
                id: rid,
                domain_id: 0,
                owner_component: Some(comp_id),
                label: comp.local_name.clone(),
                paths: BTreeSet::from([ModelPath::Field(Vec::new())]),
            });
            reader_ids.push(rid);
        } else {
            for p in all_paths {
                let rid = readers.len();
                readers.push(ReaderSite {
                    id: rid,
                    domain_id: 0,
                    owner_component: Some(comp_id),
                    label: format!("{}:{}", comp.local_name, p.display_name()),
                    paths: BTreeSet::from([p]),
                });
                reader_ids.push(rid);
            }
        }

        ComponentSummary {
            comp_id,
            reader_ids,
            child_components,
            local_fields,
            derived_val_slots,
        }
    }

    fn infer_component_param0_model_type(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
    ) -> Option<ModelType> {
        self.infer_fn_param_model_type(mod_id, fn_id, 0)
    }

    fn infer_fn_param_model_type(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        param_idx: u16,
    ) -> Option<ModelType> {
        let (_, _, ty) = self.prog.modules[mod_id]
            .tree
            .ui_meta
            .param_types
            .iter()
            .find(|(fid, pidx, _)| *fid == fn_id && *pidx == param_idx)?;
        resolve_type_for_hint(self.prog, self.layout, mod_id, ty)
    }

    fn analyze_subscriptions_fn(
        &mut self,
        helpers: &[HelperSummary],
        sub_hid: usize,
        readers: &mut Vec<ReaderSite>,
    ) -> usize {
        let h = self.prog.helpers[sub_hid].clone();
        let mut preads = vec![BTreeSet::new(); 1];
        let mut bufs = BTreeSet::new();
        let mut impure = None;
        let mut dummy_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
        let mut dummy_c = BTreeSet::new();
        let mut dummy_l = Vec::new();
        let mut dummy_v = 0usize;

        self.scan_function_ir(
            h.module_id,
            h.fn_id,
            &h.local_name,
            ScanRole::Subscriptions,
            0,
            self.layout.root_type.clone(),
            helpers,
            &mut preads,
            &mut bufs,
            &mut impure,
            &mut dummy_w,
            &mut dummy_c,
            &mut dummy_l,
            &mut dummy_v,
        );

        let mut paths = preads.into_iter().next().unwrap_or_default();
        for b in bufs {
            paths.insert(ModelPath::Buffer(b));
        }
        let rid = readers.len();
        readers.push(ReaderSite {
            id: rid,
            domain_id: 0,
            owner_component: None,
            label: "subscriptions".to_owned(),
            paths,
        });
        rid
    }

    /// Core symbolic IR scanner over `(mod_id, fn_id)`.
    #[allow(clippy::too_many_lines)]
    fn scan_function_ir(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        caller_name: &str,
        role: ScanRole,
        domain_id: DomainId,
        param0_ty: Option<ModelType>,
        helpers: &[HelperSummary],
        param_reads: &mut [BTreeSet<ModelPath>],
        buffer_reads: &mut BTreeSet<u16>,
        impure_site: &mut Option<(ModuleId, usize, String)>,
        tx_writes: &mut (
            BTreeSet<ModelPath>,
            BTreeSet<ModelPath>,
            Vec<(DomainId, ModelPath)>,
        ),
        child_components: &mut BTreeSet<usize>,
        local_fields: &mut Vec<(String, LocalFieldKind)>,
        derived_val_slots: &mut usize,
    ) -> Vec<(usize, Vec<String>, bool, usize)> {
        let mut composed_sub_txs = Vec::new();
        let mod_role = self.prog.modules[mod_id].role;
        if mod_role != ModuleRole::App {
            return composed_sub_txs;
        }

        // Identify handler-typed props (`on*`) on `View` components for `PUI403`
        let handler_prop_names = self.collect_component_handler_prop_names(mod_id, fn_id);

        // Identify backward jump ranges `[loop_header .. back_edge]` to detect loops (`PUI401`, `PUI610`)
        // and forward branch ranges to distinguish unconditional vs conditional `tx` writes!
        let (ops_len, loop_ranges, branch_ranges, has_catch, fn_start_off, local_count, arg_count) = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            let mut loops = Vec::new();
            let mut branches = Vec::new();
            let mut catch_off = None;
            for (idx, sop) in func.ops.iter().enumerate() {
                if let IrOp::Bytecode(ref insn) = sop.op {
                    match *insn {
                        Instruction::Goto(t) | Instruction::IfFalse(t) | Instruction::IfTrue(t) => {
                            let tu = t as usize;
                            if tu <= idx {
                                loops.push(tu..=idx);
                            } else {
                                branches.push(idx..tu);
                            }
                        }
                        Instruction::Catch(_) => {
                            let off = sop
                                .pc_site
                                .map_or(func.source.span.start.byte_offset, |s| s.as_usize());
                            catch_off = Some(off);
                        }
                        _ => {}
                    }
                }
            }
            (
                func.ops.len(),
                loops,
                branches,
                catch_off,
                func.source.span.start.byte_offset,
                func.locals.len(),
                func.parameters.len(),
            )
        };

        // Check `PUI210` (`try`/`catch` in `tx`). `PUI401` withdrawn (`D3`: handler bodies are any JavaScript).
        if let Some(coff) = has_catch
            && matches!(role, ScanRole::Tx { .. })
        {
            let sp = self.prog.span_at_offset(mod_id, coff);
            self.prog.diagnostics.push(UiDiagnostic::for_code(
                "PUI210",
                self.strict_mode,
                sp,
                "`try` / `catch` / `finally` inside a transaction body blocks Perceus in-place reuse.",
                "Validate preconditions with `if` checks before mutating the draft, or handle fallible I/O via `fx.request(...)`.",
            ));
        }

        // Seed initial argument symbolic values
        let mut arg_syms: Vec<SymVal> = vec![SymVal::Unknown; arg_count.max(4)];
        if let Some(call_args) = self.pending_closure_call_args.take() {
            for slot in arg_syms.iter_mut().take(arg_count) {
                *slot = SymVal::Scalar;
            }
            for (i, a) in call_args.into_iter().enumerate() {
                if let Some(slot) = arg_syms.get_mut(i) {
                    *slot = a;
                }
            }
        } else if matches!(role, ScanRole::Helper) {
            for (pi, slot) in arg_syms.iter_mut().enumerate().take(arg_count) {
                let resolved = self.infer_fn_param_model_type(mod_id, fn_id, pi as u16);
                if resolved
                    .as_ref()
                    .is_some_and(ModelType::is_scalar_or_string)
                {
                    *slot = SymVal::Scalar;
                } else {
                    let ty = resolved.or_else(|| if pi == 0 { param0_ty.clone() } else { None });
                    *slot = SymVal::ModelSlice {
                        param_idx: pi as u16,
                        domain_id: 0,
                        fields: Vec::new(),
                        ty,
                        is_array_elem: false,
                    };
                }
            }
        } else if arg_count >= 1 {
            if matches!(role, ScanRole::EventHandler { .. } | ScanRole::Init) {
                arg_syms[0] = SymVal::Scalar;
            } else if matches!(role, ScanRole::View { .. }) && param0_ty.is_none() {
                if self.closure_env_stack.is_empty() {
                    arg_syms[0] =
                        self.build_component_props_sym(mod_id, fn_id, &handler_prop_names);
                } else {
                    arg_syms[0] = SymVal::Unknown;
                }
            } else {
                arg_syms[0] = SymVal::ModelSlice {
                    param_idx: 0,
                    domain_id,
                    fields: Vec::new(),
                    ty: param0_ty.clone(),
                    is_array_elem: false,
                };
            }
        }
        if matches!(role, ScanRole::Tx { .. }) && arg_count >= 2 {
            // Check if last parameter is `: Fx` or named `fx`
            let is_fx_last = {
                let tree = &self.prog.modules[mod_id].tree;
                let last_idx = (arg_count - 1) as u16;
                let typed_fx = tree.ui_meta.param_types.iter().any(|(fid, pidx, ty)| {
                    *fid == fn_id
                        && *pidx == last_idx
                        && matches!(ty, UiTypeExpr::Ref { name, .. } if name == "Fx")
                });
                let named_fx = tree.functions[fn_id]
                    .parameters
                    .get(last_idx as usize)
                    .and_then(|n| *n)
                    .is_some_and(|nid| tree.names.name(nid) == "fx");
                typed_fx || named_fx
            };
            if is_fx_last {
                arg_syms[arg_count - 1] = SymVal::FxOutlet;
            }
        }
        if matches!(role, ScanRole::Subscriptions) && arg_count >= 2 {
            arg_syms[1] = SymVal::SubBuilder;
        }

        let mut local_syms: Vec<SymVal> = vec![SymVal::Unknown; local_count + 8];
        // Mirror formal parameter symbols onto parameter storage locals so child closures
        // capturing a parameter via `ClosureSource::ParentLocal(pl)` see `arg_syms[pidx]`!
        {
            let tree = &self.prog.modules[mod_id].tree;
            let func = &tree.functions[fn_id];
            for (pidx, pname_opt) in func.parameters.iter().enumerate() {
                let Some(arg_sv) = arg_syms.get(pidx).cloned() else {
                    continue;
                };
                if matches!(arg_sv, SymVal::Unknown) {
                    continue;
                }
                if let Some(pnid) = *pname_opt {
                    let pname = tree.names.name(pnid);
                    for b in &func.bindings {
                        if tree.names.name(b.name) == pname
                            && let BindingStorage::Local(loc) = b.storage
                            && let Some(slot) = local_syms.get_mut(usize::from(loc))
                        {
                            *slot = arg_sv.clone();
                        }
                    }
                }
            }
        }
        // Track fresh uncloned object `alloc_id` store counts for `PUI110`!
        let mut next_alloc_id = 1usize;
        let mut alloc_store_count: BTreeMap<usize, usize> = BTreeMap::new();

        // Map `local_slot -> is_const` for `derived_val_slots` accounting in views
        let const_locals: BTreeSet<u16> = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            func.bindings
                .iter()
                .filter_map(|b| match (b.kind, b.storage) {
                    (
                        crate::engine::compiler::model::bindings::BindingKind::Lexical {
                            is_const: true,
                        },
                        BindingStorage::Local(l),
                    ) => Some(l),
                    _ => None,
                })
                .collect()
        };

        // Pre-map `for (const x of model.arr)` assignment targets so linear scan sees the element slice!
        let mut for_of_assign_elem: BTreeMap<usize, SymVal> = BTreeMap::new();
        {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            for expr_jump in 0..ops.len() {
                let IrOp::Bytecode(Instruction::Goto(et_u32)) = ops[expr_jump].op else {
                    continue;
                };
                let assign_target = expr_jump + 1;
                let expr_target = et_u32 as usize;
                if expr_target <= assign_target || expr_target >= ops.len() {
                    continue;
                }
                if !matches!(
                    ops[expr_target - 1].op,
                    IrOp::Bytecode(Instruction::Goto(_))
                ) {
                    continue;
                }
                let Some(for_of_pc) = (expr_target..ops.len())
                    .find(|&p| matches!(ops[p].op, IrOp::Bytecode(Instruction::ForOfStart)))
                else {
                    continue;
                };
                if for_of_pc + 1 >= ops.len() {
                    continue;
                }
                let IrOp::Bytecode(Instruction::Goto(nt_u32)) = ops[for_of_pc + 1].op else {
                    continue;
                };
                let next_target = nt_u32 as usize;
                if next_target + 1 >= ops.len()
                    || !matches!(
                        ops[next_target].op,
                        IrOp::Bytecode(Instruction::ForOfNext(0))
                    )
                    || !matches!(
                        ops[next_target + 1].op,
                        IrOp::Bytecode(Instruction::IfFalse(at)) if at as usize == assign_target
                    )
                {
                    continue;
                }
                let mut p = expr_target;
                while p < for_of_pc && matches!(ops[p].op, IrOp::UiMark(_)) {
                    p += 1;
                }
                let Some(IrOp::Bytecode(Instruction::GetArg(a))) = ops.get(p).map(|s| &s.op) else {
                    continue;
                };
                let Some(SymVal::ModelSlice {
                    param_idx,
                    domain_id: slice_dom,
                    mut fields,
                    ty,
                    ..
                }) = arg_syms.get(usize::from(*a)).cloned()
                else {
                    continue;
                };
                p += 1;
                let mut cur_ty = ty;
                let mut ok = true;
                while p < for_of_pc {
                    match ops[p].op {
                        IrOp::UiMark(_)
                        | IrOp::LeaveScope(_)
                        | IrOp::EnterScope(_)
                        | IrOp::Bytecode(Instruction::CloseLocal(_)) => {
                            p += 1;
                        }
                        IrOp::Bytecode(Instruction::GetField(kc)) => {
                            if let Some(fname) = ir_const_string(func, kc) {
                                fields.push(fname.clone());
                                cur_ty = cur_ty.as_ref().and_then(|t| {
                                    self.layout
                                        .resolve_field_chain(t, std::slice::from_ref(&fname))
                                });
                                p += 1;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && let Some(ModelType::Array(elem_ty)) = cur_ty {
                    for_of_assign_elem.insert(
                        assign_target,
                        SymVal::ModelSlice {
                            param_idx,
                            domain_id: slice_dom,
                            fields,
                            is_array_elem: true,
                            ty: Some(*elem_ty),
                        },
                    );
                }
            }
        }

        let reachable_from_await = if matches!(role, ScanRole::EventHandler { .. }) {
            compute_reachable_from_await(&self.prog.modules[mod_id].tree.functions[fn_id].ops)
        } else {
            Vec::new()
        };
        let is_app_event_handler = matches!(role, ScanRole::EventHandler { .. })
            && self.prog.modules[mod_id].role == ModuleRole::App;

        let mut stack: Vec<SymVal> = Vec::with_capacity(32);
        let mut join_stacks: BTreeMap<usize, Vec<SymVal>> = BTreeMap::new();
        let mut unreachable_fallthrough = false;
        let mut skip_ranges_destr: Vec<Range<usize>> = Vec::new();

        let mut cur_pc_off = fn_start_off;
        for op_idx in 0..ops_len {
            if skip_ranges_destr.iter().any(|r| r.contains(&op_idx)) {
                continue;
            }
            if let Some(saved) = join_stacks.remove(&op_idx) {
                if unreachable_fallthrough {
                    stack = saved;
                    unreachable_fallthrough = false;
                } else if stack.len() == saved.len() {
                    for (slot, incoming) in stack.iter_mut().zip(saved) {
                        let prev = std::mem::replace(slot, SymVal::Unknown);
                        *slot = join_sym_val(incoming, prev);
                    }
                } else {
                    stack = saved;
                }
            } else if unreachable_fallthrough {
                unreachable_fallthrough = false;
            }
            if let Some(elem_sym) = for_of_assign_elem.get(&op_idx) {
                stack.push(elem_sym.clone());
            }
            let (op_clone, pc_off) = {
                let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                let sop = &func.ops[op_idx];
                if let Some(s) = sop.pc_site {
                    cur_pc_off = s.as_usize();
                }
                (
                    crate::engine::compiler::ui::emitter::clone_spanned_ir_op(sop).op,
                    cur_pc_off,
                )
            };
            let in_branch = branch_ranges.iter().any(|r| r.contains(&op_idx));
            let in_loop = loop_ranges.iter().any(|r| r.contains(&op_idx));

            match op_clone {
                IrOp::UiMark(_)
                | IrOp::EnterScope(_)
                | IrOp::PrepareCatchScope(_)
                | IrOp::LeaveScope(_)
                | IrOp::ParameterInitializationEnd => {}

                IrOp::UiJsx(jsx_id) => {
                    // Refresh preamble closures in `local_syms` so forward-referenced sibling
                    // helpers/locals (`const a = () => b(); const b = () => ...`) see final bindings.
                    let closure_slots: Vec<(usize, FunctionId)> = local_syms
                        .iter()
                        .enumerate()
                        .filter_map(|(li, sv)| match sv {
                            SymVal::Closure(cfid, _)
                                if self.prog.modules[mod_id].tree.functions[*cfid]
                                    .parent
                                    .is_some_and(|p| p.function == fn_id) =>
                            {
                                Some((li, *cfid))
                            }
                            _ => None,
                        })
                        .collect();
                    if !closure_slots.is_empty() {
                        let passes = closure_slots.len().clamp(1, 3);
                        for _ in 0..passes {
                            let snap = local_syms.clone();
                            for &(li, cfid) in &closure_slots {
                                let mut snap_no_self = snap.clone();
                                if let Some(self_slot) = snap_no_self.get_mut(li) {
                                    *self_slot = SymVal::Scalar;
                                }
                                let refreshed = self.derive_child_closure_syms(
                                    mod_id,
                                    cfid,
                                    &arg_syms,
                                    &snap_no_self,
                                );
                                local_syms[li] = SymVal::Closure(cfid, refreshed);
                            }
                        }
                    }
                    self.scan_jsx_subtree(
                        mod_id,
                        fn_id,
                        caller_name,
                        role,
                        domain_id,
                        param0_ty.as_ref(),
                        helpers,
                        jsx_id as usize,
                        &arg_syms,
                        &local_syms,
                        param_reads,
                        buffer_reads,
                        impure_site,
                        child_components,
                    );
                    stack.push(SymVal::JsxElement(jsx_id as usize));
                }

                IrOp::PushConstant(_) => stack.push(SymVal::Scalar),

                IrOp::MakeClosure(c_idx) => {
                    let child_fid = match self.prog.modules[mod_id].tree.functions[fn_id]
                        .constants
                        .get(c_idx as usize)
                    {
                        Some(IrConstant::Child(fid)) => Some(*fid),
                        _ => None,
                    };
                    if let Some(cfid) = child_fid
                        && matches!(role, ScanRole::Tx { .. })
                    {
                        self.check_tx_closure_capture(mod_id, fn_id, cfid, op_idx, pc_off);
                    }
                    let closure_sym = child_fid.map_or(SymVal::Unknown, |cfid| {
                        let c_env =
                            self.derive_child_closure_syms(mod_id, cfid, &arg_syms, &local_syms);
                        if matches!(role, ScanRole::EventHandler { .. })
                            && self.closure_env_stack.len() < 16
                            && self.scanned_handler_closures.insert((mod_id, cfid))
                        {
                            let mut ch_reads = vec![BTreeSet::new(); 1];
                            let mut ch_bufs = BTreeSet::new();
                            let mut ch_impure = None;
                            let mut ch_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
                            let mut ch_c = BTreeSet::new();
                            let mut ch_l = Vec::new();
                            let mut ch_v = 0usize;
                            self.closure_env_stack.push(c_env.clone());
                            self.scan_function_ir(
                                mod_id,
                                cfid,
                                caller_name,
                                role,
                                domain_id,
                                None,
                                helpers,
                                &mut ch_reads,
                                &mut ch_bufs,
                                &mut ch_impure,
                                &mut ch_w,
                                &mut ch_c,
                                &mut ch_l,
                                &mut ch_v,
                            );
                            self.closure_env_stack.pop();
                            if let Some(r0) = param_reads.first_mut()
                                && let Some(chr0) = ch_reads.into_iter().next()
                            {
                                r0.extend(chr0);
                            }
                            buffer_reads.extend(ch_bufs);
                            child_components.extend(ch_c);
                        }
                        SymVal::Closure(cfid, c_env)
                    });
                    stack.push(closure_sym);
                }

                IrOp::Bytecode(insn) => match insn {
                    Instruction::PushI32(_)
                    | Instruction::PushTrue
                    | Instruction::PushFalse
                    | Instruction::Null
                    | Instruction::Undefined => stack.push(SymVal::Scalar),

                    Instruction::GetArg(a) => {
                        stack.push(
                            arg_syms
                                .get(usize::from(a))
                                .cloned()
                                .unwrap_or(SymVal::Unknown),
                        );
                    }
                    Instruction::PutArg(a) => {
                        let v = stack.pop().unwrap_or(SymVal::Unknown);
                        if let Some(slot) = arg_syms.get_mut(usize::from(a)) {
                            *slot = if in_branch || in_loop {
                                join_sym_val(slot.clone(), v)
                            } else {
                                v
                            };
                        }
                    }
                    Instruction::SetArg(a) => {
                        let v = stack.last().cloned().unwrap_or(SymVal::Unknown);
                        if let Some(slot) = arg_syms.get_mut(usize::from(a)) {
                            *slot = if in_branch || in_loop {
                                join_sym_val(slot.clone(), v)
                            } else {
                                v
                            };
                        }
                    }

                    Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                        stack.push(
                            local_syms
                                .get(usize::from(l))
                                .cloned()
                                .unwrap_or(SymVal::Unknown),
                        );
                    }
                    Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l)
                    | Instruction::InitializeLocal(l) => {
                        let v = stack.pop().unwrap_or(SymVal::Unknown);
                        if matches!(v, SymVal::JsxElement(_))
                            && self.prog.modules[mod_id].role == ModuleRole::App
                            && self.is_user_named_local(mod_id, fn_id, l)
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI330",
                                sp,
                                "JSX elements are not runtime values and cannot be stored in a variable.",
                                "Return JSX directly from a component or place it inside `<For>`, `<Show>`, or `<Switch>`.",
                            ));
                        }
                        if is_app_event_handler
                            && sym_has_linear_non_scalar_slice(&v)
                            && self.is_user_named_local(mod_id, fn_id, l)
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI312",
                                sp,
                                "Event handler cannot store a non-scalar `Focus` object or array in a local variable because linear model references do not outlive `view()`.",
                                "Read scalar values directly (e.g. `const len = m.items.length`), compute derived values at the top of `view()`, or inspect objects inside `tx((d) => ...)`.",
                            ));
                        }
                        if matches!(role, ScanRole::View { .. })
                            && const_locals.contains(&l)
                            && !matches!(v, SymVal::Scalar | SymVal::LocalTransient)
                        {
                            *derived_val_slots += 1;
                        }
                        if let Some(slot) = local_syms.get_mut(usize::from(l)) {
                            *slot = if in_branch || in_loop {
                                join_sym_val(slot.clone(), v)
                            } else {
                                v
                            };
                        }
                    }
                    Instruction::SetLocal(l) | Instruction::SetLocalCheck(l) => {
                        let v = stack.last().cloned().unwrap_or(SymVal::Unknown);
                        if matches!(v, SymVal::JsxElement(_))
                            && self.prog.modules[mod_id].role == ModuleRole::App
                            && self.is_user_named_local(mod_id, fn_id, l)
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI330",
                                sp,
                                "JSX elements are not runtime values and cannot be assigned to a variable.",
                                "Return JSX directly from a component or place it inside `<For>`, `<Show>`, or `<Switch>`.",
                            ));
                        }
                        if is_app_event_handler
                            && sym_has_linear_non_scalar_slice(&v)
                            && self.is_user_named_local(mod_id, fn_id, l)
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI312",
                                sp,
                                "Event handler cannot store a non-scalar `Focus` object or array in a local variable because linear model references do not outlive `view()`.",
                                "Read scalar values directly (e.g. `const len = m.items.length`), compute derived values at the top of `view()`, or inspect objects inside `tx((d) => ...)`.",
                            ));
                        }
                        if let Some(slot) = local_syms.get_mut(usize::from(l)) {
                            *slot = if in_branch || in_loop {
                                join_sym_val(slot.clone(), v)
                            } else {
                                v
                            };
                        }
                    }

                    Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv) => {
                        // `PUI301` note (`D20`): check if a view reads a module-level mutable (`let`/`var`) binding.
                        if matches!(role, ScanRole::View { .. } | ScanRole::Helper)
                            && impure_site.is_none()
                            && let Some(bname) = self.mutable_module_binding_name(mod_id, fn_id, cv)
                        {
                            *impure_site = Some((
                                mod_id,
                                pc_off,
                                format!("module-level mutable variable `{bname}`"),
                            ));
                        }
                        if let Some(captured) = self
                            .closure_env_stack
                            .last()
                            .and_then(|m| m.get(&cv))
                            .cloned()
                        {
                            stack.push(captured);
                        } else if let Some(sym) =
                            self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
                        {
                            if let ResolvedSymbol::Buffer(bidx) = sym {
                                let bid = self.prog.buffers[bidx].buffer_id;
                                buffer_reads.insert(bid);
                                stack.push(SymVal::Workspace(bid));
                            } else {
                                stack.push(SymVal::Symbol(sym));
                            }
                        } else {
                            stack.push(SymVal::Unknown);
                        }
                    }

                    Instruction::GetVar(cv) | Instruction::GetVarUndef(cv) => {
                        if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                            stack.push(SymVal::Global(gname));
                        } else {
                            stack.push(SymVal::Unknown);
                        }
                    }

                    Instruction::Object => {
                        let aid = next_alloc_id;
                        next_alloc_id += 1;
                        stack.push(SymVal::FreshObject {
                            alloc_id: aid,
                            from_ordinary_call: false,
                        });
                    }
                    Instruction::ArrayFrom(cnt) => {
                        for _ in 0..cnt {
                            let elem = stack.pop().unwrap_or(SymVal::Unknown);
                            if is_app_event_handler && sym_has_linear_non_scalar_slice(&elem) {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI312",
                                    sp,
                                    "Event handler cannot embed a non-scalar `Focus` object or array inside an array literal.",
                                    "Extract primitive scalar fields first or perform array construction inside `tx((d) => ...)`.",
                                ));
                            }
                            if matches!(elem, SymVal::JsxElement(_))
                                && self.prog.modules[mod_id].role == ModuleRole::App
                            {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI330",
                                    sp,
                                    "JSX elements cannot be collected in an array; elements are not runtime values.",
                                    "Use `<For>`, `<Show>`, or `<Switch>` to describe dynamic lists and branches.",
                                ));
                            }
                            self.record_value_stored_in_container(
                                &elem,
                                role,
                                mod_id,
                                pc_off,
                                &mut alloc_store_count,
                            );
                        }
                        let aid = next_alloc_id;
                        next_alloc_id += 1;
                        stack.push(SymVal::FreshObject {
                            alloc_id: aid,
                            from_ordinary_call: false,
                        });
                    }

                    Instruction::Append => {
                        // `[...iterable]` spread!
                        let iter_val = stack.pop().unwrap_or(SymVal::Unknown);
                        if let SymVal::ModelSlice {
                            ty,
                            fields,
                            param_idx,
                            ..
                        } = &iter_val
                        {
                            if usize::from(*param_idx) < param_reads.len() {
                                param_reads[usize::from(*param_idx)]
                                    .insert(ModelPath::ArrayElements(fields.clone()));
                            }
                            let is_linear = ty.as_ref().is_none_or(ModelType::is_linear_heap);
                            if is_linear {
                                let code = if matches!(role, ScanRole::Tx { .. }) {
                                    "PUI213"
                                } else {
                                    "PUI310"
                                };
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::for_code(
                                    code,
                                    self.strict_mode,
                                    sp,
                                    "Array spread `[...arr]` on a linear model array copies and shares element references.",
                                    "Use `<For>` / `select(...)` in views, or linear `DraftArray` operations (`push`, `removeWhere`) in transactions.",
                                ));
                            }
                        }
                        // `Append` consumes `(array, index, iterable)` -> pushes `(array, index)`
                    }

                    Instruction::DefineField(_key_c) => {
                        let val = stack.pop().unwrap_or(SymVal::Unknown);
                        if is_app_event_handler && sym_has_linear_non_scalar_slice(&val) {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI312",
                                sp,
                                "Event handler cannot embed a non-scalar `Focus` object or array inside an object literal.",
                                "Extract primitive scalar fields first or perform object construction inside `tx((d) => ...)`.",
                            ));
                        }
                        self.record_value_stored_in_container(
                            &val,
                            role,
                            mod_id,
                            pc_off,
                            &mut alloc_store_count,
                        );
                    }
                    Instruction::DefineArrayEl => {
                        let val = stack.pop().unwrap_or(SymVal::Unknown);
                        if is_app_event_handler && sym_has_linear_non_scalar_slice(&val) {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI312",
                                sp,
                                "Event handler cannot embed a non-scalar `Focus` object or array inside an array literal.",
                                "Extract primitive scalar fields first or perform array construction inside `tx((d) => ...)`.",
                            ));
                        }
                        self.record_value_stored_in_container(
                            &val,
                            role,
                            mod_id,
                            pc_off,
                            &mut alloc_store_count,
                        );
                    }

                    Instruction::GetField(key_c) => {
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        let fname = ir_const_string(
                            &self.prog.modules[mod_id].tree.functions[fn_id],
                            key_c,
                        )
                        .unwrap_or_default();
                        if is_app_event_handler {
                            if reachable_from_await.get(op_idx).copied().unwrap_or(false)
                                && sym_has_any_model_slice(&base)
                            {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI312",
                                    sp,
                                    "Borrowed `Focus<T>` cannot be read after `await` in an `async` event handler because later ticks may have mutated the model.",
                                    "Snapshot needed scalar values into `const` locals before `await`, or read live state inside `tx((d) => ...)`.",
                                ));
                            } else if sym_has_nullable_model_slice(&base) {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI312",
                                    sp,
                                    format!(
                                        "Property `.{fname}` on a nullable `Focus` value inside an event handler cannot be eagerly hoisted to render time without changing null-throw semantics."
                                    ),
                                    format!(
                                        "Compute `const val = m...?.{fname} ?? fallback` at the top of `view()` before JSX, or read inside `tx((d) => ...)`."
                                    ),
                                ));
                            }
                        }
                        let next_sym =
                            self.step_get_field(base, &fname, &handler_prop_names, param_reads);
                        stack.push(next_sym);
                    }

                    Instruction::GetField2(key_c) => {
                        let base = stack.last().cloned().unwrap_or(SymVal::Unknown);
                        if is_app_event_handler {
                            if reachable_from_await.get(op_idx).copied().unwrap_or(false)
                                && sym_has_any_model_slice(&base)
                            {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI312",
                                    sp,
                                    "Borrowed `Focus<T>` cannot be read after `await` in an `async` event handler because later ticks may have mutated the model.",
                                    "Snapshot needed scalar values into `const` locals before `await`, or read live state inside `tx((d) => ...)`.",
                                ));
                            } else if sym_has_nullable_model_slice(&base) {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI312",
                                    sp,
                                    "Method/property read on a nullable `Focus` value inside an event handler cannot be eagerly hoisted to render time.",
                                    "Compute the derived scalar at the top of `view()` before JSX, or read inside `tx((d) => ...)`.",
                                ));
                            }
                        }
                        let fname = ir_const_string(
                            &self.prog.modules[mod_id].tree.functions[fn_id],
                            key_c,
                        )
                        .unwrap_or_default();
                        let is_destr_get = self.prog.modules[mod_id].tree.functions[fn_id]
                            .ops
                            .get(op_idx + 1)
                            .is_some_and(|s| {
                                matches!(
                                    s.op,
                                    IrOp::Bytecode(
                                        Instruction::InitializeLocal(_)
                                            | Instruction::PutLocal(_)
                                            | Instruction::SetLocal(_)
                                            | Instruction::Dup
                                    )
                                )
                            });
                        let method_sym = match &base {
                            SymVal::Global(g) => SymVal::GlobalMethod {
                                global: g.clone(),
                                method: fname,
                            },
                            SymVal::ModelSlice { fields, .. }
                                if fields.is_empty() && handler_prop_names.contains(&fname) =>
                            {
                                SymVal::HandlerProp(fname)
                            }
                            SymVal::ModelSlice { .. } | SymVal::Union(_) if !is_destr_get => {
                                SymVal::SliceMethod {
                                    slice: Box::new(base),
                                    method: fname,
                                }
                            }
                            SymVal::FxOutlet => SymVal::FxMethod(fname),
                            SymVal::SubBuilder => SymVal::SubMethod(fname),
                            SymVal::Symbol(ResolvedSymbol::Port(pidx)) => SymVal::PortMember {
                                port_idx: *pidx,
                                member_name: fname,
                            },
                            _ => {
                                if !is_destr_get && matches!(fname.as_str(), "map" | "push") {
                                    SymVal::NamedMethod(fname)
                                } else {
                                    self.step_get_field(
                                        base,
                                        &fname,
                                        &handler_prop_names,
                                        param_reads,
                                    )
                                }
                            }
                        };
                        stack.push(method_sym);
                    }

                    Instruction::GetArrayEl => {
                        let _idx = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        if is_app_event_handler && sym_has_linear_non_scalar_slice(&base) {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI312",
                                sp,
                                "Indexing a `Focus` array (`arr[i]`) inside an event handler cannot be eagerly hoisted to render time without changing bounds/short-circuit semantics.",
                                "Compute the scalar at the top of `view()` before JSX (e.g. `const v = m.items[0]?.id ?? -1`), or pass the index into `tx((d, idx) => ...)`.",
                            ));
                        }
                        match base {
                            SymVal::ModelSlice {
                                param_idx,
                                domain_id: dom,
                                fields,
                                ty,
                                ..
                            } => {
                                if usize::from(param_idx) < param_reads.len() {
                                    param_reads[usize::from(param_idx)]
                                        .insert(ModelPath::ArrayStructure(fields.clone()));
                                    param_reads[usize::from(param_idx)]
                                        .insert(ModelPath::ArrayElements(fields.clone()));
                                }
                                let elem_ty = match ty {
                                    Some(ModelType::Array(inner)) => Some(*inner),
                                    Some(ModelType::Shared) => Some(ModelType::Shared),
                                    _ => None,
                                };
                                stack.push(SymVal::ModelSlice {
                                    param_idx,
                                    domain_id: dom,
                                    fields,
                                    ty: elem_ty,
                                    is_array_elem: true,
                                });
                            }
                            SymVal::Union(items) => {
                                let mut acc = SymVal::Unknown;
                                for item in items {
                                    if let SymVal::ModelSlice {
                                        param_idx,
                                        domain_id: dom,
                                        fields,
                                        ty,
                                        ..
                                    } = item
                                    {
                                        if usize::from(param_idx) < param_reads.len() {
                                            param_reads[usize::from(param_idx)]
                                                .insert(ModelPath::ArrayStructure(fields.clone()));
                                            param_reads[usize::from(param_idx)]
                                                .insert(ModelPath::ArrayElements(fields.clone()));
                                        }
                                        let elem_ty = match ty {
                                            Some(ModelType::Array(inner)) => Some(*inner),
                                            Some(ModelType::Shared) => Some(ModelType::Shared),
                                            _ => None,
                                        };
                                        acc = join_sym_val(
                                            acc,
                                            SymVal::ModelSlice {
                                                param_idx,
                                                domain_id: dom,
                                                fields,
                                                ty: elem_ty,
                                                is_array_elem: true,
                                            },
                                        );
                                    }
                                }
                                stack.push(acc);
                            }
                            SymVal::Workspace(bid) => {
                                buffer_reads.insert(bid);
                                stack.push(SymVal::Scalar);
                            }
                            _ => stack.push(SymVal::Unknown),
                        }
                    }

                    Instruction::GetArrayEl2 => {
                        let _idx = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.last().cloned().unwrap_or(SymVal::Unknown);
                        if is_app_event_handler && sym_has_linear_non_scalar_slice(&base) {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI312",
                                sp,
                                "Indexing a `Focus` array (`arr[i]`) inside an event handler cannot be eagerly hoisted to render time without changing bounds/short-circuit semantics.",
                                "Compute the scalar at the top of `view()` before JSX (e.g. `const v = m.items[0]?.id ?? -1`), or pass the index into `tx((d, idx) => ...)`.",
                            ));
                        }
                        let mut slices = Vec::new();
                        collect_model_slices_from_sym(&base, &mut slices);
                        for sl in slices {
                            if let SymVal::ModelSlice {
                                param_idx, fields, ..
                            } = sl
                                && usize::from(*param_idx) < param_reads.len()
                            {
                                param_reads[usize::from(*param_idx)]
                                    .insert(ModelPath::ArrayStructure(fields.clone()));
                                param_reads[usize::from(*param_idx)]
                                    .insert(ModelPath::ArrayElements(fields.clone()));
                            }
                        }
                        stack.push(SymVal::Unknown);
                    }

                    Instruction::PutField(key_c) => {
                        let val = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        let fname = ir_const_string(
                            &self.prog.modules[mod_id].tree.functions[fn_id],
                            key_c,
                        )
                        .unwrap_or_default();
                        self.handle_property_write(
                            mod_id,
                            fn_id,
                            op_idx,
                            pc_off,
                            role,
                            &base,
                            Some(&fname),
                            &val,
                            in_branch || in_loop,
                            tx_writes,
                            &mut alloc_store_count,
                        );
                    }

                    Instruction::PutArrayEl => {
                        let val = stack.pop().unwrap_or(SymVal::Unknown);
                        let _key = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        if let SymVal::Workspace(_) = &base
                            && matches!(role, ScanRole::View { .. })
                            && impure_site.is_none()
                        {
                            *impure_site = Some((
                                mod_id,
                                pc_off,
                                "mutating numeric `buffer` workspace".to_owned(),
                            ));
                        }
                        self.handle_property_write(
                            mod_id,
                            fn_id,
                            op_idx,
                            pc_off,
                            role,
                            &base,
                            None,
                            &val,
                            in_branch || in_loop,
                            tx_writes,
                            &mut alloc_store_count,
                        );
                    }

                    Instruction::Delete => {
                        let _key = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        if let SymVal::ModelSlice { ty, .. } = &base
                            && ty.as_ref().is_none_or(ModelType::is_linear_heap)
                        {
                            let code = if matches!(role, ScanRole::View { .. }) {
                                "PUI311"
                            } else {
                                "PUI120"
                            };
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::for_code(
                                code,
                                self.strict_mode,
                                sp,
                                "`delete` on a model property violates fixed `PackedStruct` layout and read-only `Focus`.",
                                "Set nullable fields to `null` inside a transaction instead of `delete`.",
                            ));
                        }
                        stack.push(SymVal::Scalar);
                    }

                    Instruction::ForOfStart => {
                        let target = stack.pop().unwrap_or(SymVal::Unknown);
                        let mut slices = Vec::new();
                        collect_model_slices_from_sym(&target, &mut slices);
                        for sl in slices {
                            if let SymVal::ModelSlice {
                                param_idx, fields, ..
                            } = sl
                                && usize::from(*param_idx) < param_reads.len()
                            {
                                param_reads[usize::from(*param_idx)]
                                    .insert(ModelPath::ArrayStructure(fields.clone()));
                                param_reads[usize::from(*param_idx)]
                                    .insert(ModelPath::ArrayElements(fields.clone()));
                            }
                        }
                        stack.push(SymVal::Unknown);
                        stack.push(SymVal::Unknown);
                        stack.push(SymVal::Unknown);
                    }
                    Instruction::ForOfNext(_) => {
                        stack.push(SymVal::Unknown);
                        stack.push(SymVal::Scalar);
                    }
                    Instruction::IteratorClose => {
                        for _ in 0..3 {
                            let _ = stack.pop();
                        }
                    }
                    Instruction::IteratorClosePreserve => {
                        let ret = stack.pop().unwrap_or(SymVal::Unknown);
                        for _ in 0..3 {
                            let _ = stack.pop();
                        }
                        stack.push(ret);
                    }

                    Instruction::ForInStart => {
                        let target = stack.pop().unwrap_or(SymVal::Unknown);
                        if let SymVal::ModelSlice { ty, .. } = &target
                            && ty.as_ref().is_none_or(ModelType::is_linear_heap)
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::for_code(
                                "PUI120",
                                self.strict_mode,
                                sp,
                                "`for...in` enumerates keys dynamically, inflating `PackedStruct` into a dictionary.",
                                "Read static interface fields directly, or wrap dynamic dictionaries in `Shared<Record<string, V>>`.",
                            ));
                        }
                        stack.push(SymVal::Unknown);
                    }

                    Instruction::Call(argc_u16) => {
                        let argc = usize::from(argc_u16);
                        let mut args = Vec::with_capacity(argc);
                        for _ in 0..argc {
                            args.push(stack.pop().unwrap_or(SymVal::Unknown));
                        }
                        args.reverse();
                        let callee = stack.pop().unwrap_or(SymVal::Unknown);

                        let ret = self.handle_direct_call(
                            mod_id,
                            fn_id,
                            caller_name,
                            op_idx,
                            pc_off,
                            role,
                            callee,
                            &args,
                            &arg_syms,
                            &local_syms,
                            helpers,
                            param_reads,
                            buffer_reads,
                            impure_site,
                            Some(tx_writes),
                            local_fields,
                            &mut next_alloc_id,
                            &mut composed_sub_txs,
                        );
                        stack.push(ret);
                    }

                    Instruction::CallMethod(argc_u16) => {
                        let argc = usize::from(argc_u16);
                        let mut args = Vec::with_capacity(argc);
                        for _ in 0..argc {
                            args.push(stack.pop().unwrap_or(SymVal::Unknown));
                        }
                        args.reverse();
                        let method = stack.pop().unwrap_or(SymVal::Unknown);
                        let receiver = stack.pop().unwrap_or(SymVal::Unknown);

                        let ret = self.handle_method_call(
                            mod_id,
                            fn_id,
                            caller_name,
                            op_idx,
                            pc_off,
                            role,
                            receiver,
                            method,
                            &args,
                            in_loop,
                            in_branch || in_loop,
                            param_reads,
                            impure_site,
                            tx_writes,
                            &mut alloc_store_count,
                        );
                        stack.push(ret);
                    }

                    Instruction::Construct(argc_u16) => {
                        let argc = usize::from(argc_u16);
                        for _ in 0..argc {
                            let _ = stack.pop();
                        }
                        let _new_target = stack.pop();
                        let ctor = stack.pop().unwrap_or(SymVal::Unknown);
                        if let SymVal::Global(g) = &ctor {
                            if g == "Date" && impure_site.is_none() {
                                *impure_site = Some((mod_id, pc_off, "`new Date()`".to_owned()));
                            } else if g == "Proxy" {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::for_code(
                                    "PUI120",
                                    self.strict_mode,
                                    sp,
                                    "`new Proxy(...)` is not supported on linear model structs.",
                                    "Store custom or proxy-wrapped objects in a `Shared<T>` island or build them in an ordinary `.ts` helper module.",
                                ));
                            }
                        }
                        stack.push(SymVal::Unknown);
                    }

                    Instruction::Return => {
                        let ret_val = stack.pop().unwrap_or(SymVal::Unknown);
                        if is_app_event_handler && sym_has_linear_non_scalar_slice(&ret_val) {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI312",
                                sp,
                                "Event handler cannot return a non-scalar `Focus` object or array reference.",
                                "Return `void` or a primitive scalar from event handlers.",
                            ));
                        }
                        if matches!(role, ScanRole::Tx { .. })
                            && matches!(ret_val, SymVal::ModelSlice { .. })
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::for_code(
                                "PUI215",
                                self.strict_mode,
                                sp,
                                "Transaction cannot return a `Draft` reference that outlives the transaction.",
                                "Mutate `d` in place and return `void` (`return;`).",
                            ));
                        }
                        unreachable_fallthrough = true;
                    }

                    Instruction::Drop => {
                        let _ = stack.pop();
                    }
                    Instruction::Nip => {
                        let top = stack.pop().unwrap_or(SymVal::Unknown);
                        let _ = stack.pop();
                        stack.push(top);
                    }
                    Instruction::Dup => {
                        let top = stack.last().cloned().unwrap_or(SymVal::Unknown);
                        stack.push(top);
                    }
                    Instruction::Dup1 => {
                        let top = stack.pop().unwrap_or(SymVal::Unknown);
                        let below = stack.last().cloned().unwrap_or(SymVal::Unknown);
                        stack.push(below);
                        stack.push(top);
                    }
                    Instruction::Swap => {
                        if stack.len() >= 2 {
                            let n = stack.len();
                            stack.swap(n - 1, n - 2);
                        }
                    }
                    Instruction::Insert2 => {
                        // `base val -> val base val`
                        let val = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        stack.push(val.clone());
                        stack.push(base);
                        stack.push(val);
                    }
                    Instruction::Insert3 => {
                        // `base key val -> val base key val`
                        let val = stack.pop().unwrap_or(SymVal::Unknown);
                        let key = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        stack.push(val.clone());
                        stack.push(base);
                        stack.push(key);
                        stack.push(val);
                    }
                    Instruction::Perm3 => {
                        // `base old new -> old base new`
                        let new_v = stack.pop().unwrap_or(SymVal::Unknown);
                        let old_v = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        stack.push(old_v);
                        stack.push(base);
                        stack.push(new_v);
                    }
                    Instruction::Perm4 => {
                        let new_v = stack.pop().unwrap_or(SymVal::Unknown);
                        let old_v = stack.pop().unwrap_or(SymVal::Unknown);
                        let key = stack.pop().unwrap_or(SymVal::Unknown);
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        stack.push(old_v);
                        stack.push(base);
                        stack.push(key);
                        stack.push(new_v);
                    }
                    Instruction::ToObject => {}
                    Instruction::Goto(init_t_u32) => {
                        // QuickJS Form-A control-inverted lexical destructuring:
                        // `op_idx: Goto(init_t); (op_idx+1)..(init_t-1): pattern; (init_t-1): Goto(done_t); init_t..(done_t-1): init_expr; (done_t-1): Goto(op_idx+1)`
                        let init_t = init_t_u32 as usize;
                        let matched_destr = {
                            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                            let ops = &func.ops;
                            if init_t > op_idx + 2
                                && init_t < ops.len()
                                && let IrOp::Bytecode(Instruction::Goto(done_t_u32)) =
                                    ops[init_t - 1].op
                            {
                                let done_t = done_t_u32 as usize;
                                if done_t > init_t + 1
                                    && done_t <= ops.len()
                                    && matches!(
                                        ops[done_t - 1].op,
                                        IrOp::Bytecode(Instruction::Goto(back_u32))
                                            if back_u32 as usize == op_idx + 1
                                    )
                                {
                                    Some((init_t, done_t))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some((init_t, done_t)) = matched_destr {
                            let init_sym = self.eval_simple_destr_init_slice(
                                mod_id,
                                fn_id,
                                init_t..(done_t - 1),
                                &arg_syms,
                                &local_syms,
                                &handler_prop_names,
                                param_reads,
                            );
                            stack.push(init_sym);
                            skip_ranges_destr.push((init_t - 1)..done_t);
                        } else {
                            if init_t > op_idx {
                                merge_stack_into(&mut join_stacks, init_t, &stack);
                            }
                            unreachable_fallthrough = true;
                        }
                    }
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) => {
                        let _ = stack.pop();
                        if (t as usize) > op_idx {
                            merge_stack_into(&mut join_stacks, t as usize, &stack);
                        }
                    }
                    Instruction::Throw => {
                        let _ = stack.pop();
                        unreachable_fallthrough = true;
                    }

                    other => {
                        let (popped, pushed) = other.stack_effect();
                        for _ in 0..popped {
                            let _ = stack.pop();
                        }
                        for _ in 0..pushed {
                            stack.push(SymVal::Scalar);
                        }
                    }
                },

                other_ir => {
                    let (popped, pushed) = other_ir.stack_effect();
                    for _ in 0..popped {
                        let _ = stack.pop();
                    }
                    for _ in 0..pushed {
                        stack.push(SymVal::Unknown);
                    }
                }
            }
        }

        composed_sub_txs
    }

    fn collect_component_handler_prop_names(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
    ) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for (fid, pidx, ty) in &self.prog.modules[mod_id].tree.ui_meta.param_types {
            if *fid == fn_id && *pidx == 0 {
                if let UiTypeExpr::Object { members, .. } = ty {
                    for m in members {
                        if let crate::engine::compiler::ui::front_end::UiObjectMember::Property {
                            name,
                            ty: pty,
                            ..
                        } = m
                            && (matches!(pty, UiTypeExpr::Function { .. })
                                || is_on_handler_name(name))
                        {
                            names.insert(name.clone());
                        }
                    }
                } else if let UiTypeExpr::Ref { name: rname, .. } = ty
                    && let Some(
                        crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                            imod,
                            iidx,
                        ),
                    ) = self.prog.resolve_type_name(mod_id, rname)
                {
                    for m in &self.prog.modules[imod].tree.ui_meta.interfaces[iidx].members {
                        if let crate::engine::compiler::ui::front_end::UiObjectMember::Property {
                            name,
                            ty: pty,
                            ..
                        } = m
                            && (matches!(pty, UiTypeExpr::Function { .. })
                                || is_on_handler_name(name))
                        {
                            names.insert(name.clone());
                        }
                    }
                }
            }
        }
        names
    }

    fn build_component_props_sym(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        handler_prop_names: &BTreeSet<String>,
    ) -> SymVal {
        let mut props = BTreeMap::new();
        let mut has_type_annot = false;
        let mut prop_defs: Vec<(ModuleId, String, UiTypeExpr)> = Vec::new();
        for (fid, pidx, ty) in &self.prog.modules[mod_id].tree.ui_meta.param_types {
            if *fid == fn_id && *pidx == 0 {
                has_type_annot = true;
                self.collect_object_type_properties(mod_id, ty, &mut prop_defs);
            }
        }
        for (type_mod, name, pty) in prop_defs {
            if handler_prop_names.contains(&name) {
                props.insert(name.clone(), (SymVal::HandlerProp(name), Vec::new()));
                continue;
            }
            if let Some(prop_mty) = resolve_type_for_hint(self.prog, self.layout, type_mod, &pty) {
                if prop_mty.is_scalar_or_string() {
                    props.insert(name, (SymVal::Scalar, Vec::new()));
                    continue;
                }
                if Some(&prop_mty) == self.layout.root_type.as_ref() {
                    props.insert(
                        name,
                        (
                            SymVal::ModelSlice {
                                param_idx: 0,
                                domain_id: 0,
                                fields: Vec::new(),
                                ty: Some(prop_mty),
                                is_array_elem: false,
                            },
                            Vec::new(),
                        ),
                    );
                    continue;
                }
                let (field_chains, array_elem_chains) =
                    find_root_chains_for_model_type(self.layout, &prop_mty);
                if field_chains.len() == 1 && array_elem_chains.is_empty() {
                    props.insert(
                        name,
                        (
                            SymVal::ModelSlice {
                                param_idx: 0,
                                domain_id: 0,
                                fields: field_chains.into_iter().next().expect("len == 1"),
                                ty: Some(prop_mty),
                                is_array_elem: false,
                            },
                            Vec::new(),
                        ),
                    );
                } else if !field_chains.is_empty() || !array_elem_chains.is_empty() {
                    let mut pre_reads = Vec::new();
                    for fc in field_chains {
                        pre_reads.push(ModelPath::Field(fc));
                    }
                    for ac in array_elem_chains {
                        pre_reads.push(ModelPath::ArrayElements(ac));
                    }
                    props.insert(
                        name,
                        (
                            SymVal::ModelSlice {
                                param_idx: 0,
                                domain_id: 0,
                                fields: Vec::new(),
                                ty: Some(prop_mty),
                                is_array_elem: true,
                            },
                            pre_reads,
                        ),
                    );
                } else {
                    props.insert(name, (SymVal::Scalar, Vec::new()));
                }
            } else {
                props.insert(name, (SymVal::Scalar, Vec::new()));
            }
        }
        SymVal::PropsDict {
            props,
            has_type_annot,
        }
    }

    fn collect_object_type_properties(
        &self,
        mod_id: ModuleId,
        ty: &UiTypeExpr,
        out: &mut Vec<(ModuleId, String, UiTypeExpr)>,
    ) {
        match ty {
            UiTypeExpr::Object { members, .. } => {
                for m in members {
                    if let crate::engine::compiler::ui::front_end::UiObjectMember::Property {
                        name,
                        ty: pty,
                        ..
                    } = m
                    {
                        out.push((mod_id, name.clone(), pty.clone()));
                    }
                }
            }
            UiTypeExpr::Ref { name: rname, .. } => {
                match self.prog.resolve_type_name(mod_id, rname) {
                    Some(
                        crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                            imod,
                            iidx,
                        ),
                    ) => {
                        for m in &self.prog.modules[imod].tree.ui_meta.interfaces[iidx].members {
                            if let crate::engine::compiler::ui::front_end::UiObjectMember::Property {
                                name,
                                ty: pty,
                                ..
                            } = m
                            {
                                out.push((imod, name.clone(), pty.clone()));
                            }
                        }
                    }
                    Some(
                        crate::engine::compiler::ui::module_graph::ResolvedTypeRef::TypeAlias(
                            amod,
                            aidx,
                        ),
                    ) => {
                        let rhs = self.prog.modules[amod].tree.ui_meta.type_aliases[aidx]
                            .ty
                            .clone();
                        self.collect_object_type_properties(amod, &rhs, out);
                    }
                    _ => {}
                }
            }
            UiTypeExpr::Intersection(parts, _) => {
                for p in parts {
                    self.collect_object_type_properties(mod_id, p, out);
                }
            }
            _ => {}
        }
    }

    fn eval_simple_destr_init_slice(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        arg_syms: &[SymVal],
        local_syms: &[SymVal],
        handler_prop_names: &BTreeSet<String>,
        param_reads: &mut [BTreeSet<ModelPath>],
    ) -> SymVal {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let mut cur = None;
        for sop in &func.ops[range] {
            match sop.op {
                IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_) => {}
                IrOp::Bytecode(Instruction::GetArg(a)) if cur.is_none() => {
                    cur = Some(
                        arg_syms
                            .get(usize::from(a))
                            .cloned()
                            .unwrap_or(SymVal::Unknown),
                    );
                }
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l))
                    if cur.is_none() =>
                {
                    cur = Some(
                        local_syms
                            .get(usize::from(l))
                            .cloned()
                            .unwrap_or(SymVal::Unknown),
                    );
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv))
                    if cur.is_none() =>
                {
                    cur = Some(
                        self.closure_env_stack
                            .last()
                            .and_then(|m| m.get(&cv))
                            .cloned()
                            .unwrap_or(SymVal::Unknown),
                    );
                }
                IrOp::Bytecode(Instruction::GetField(kc)) if cur.is_some() => {
                    let fname = ir_const_string(func, kc).unwrap_or_default();
                    let base = cur.take().unwrap_or(SymVal::Unknown);
                    cur = Some(self.step_get_field(base, &fname, handler_prop_names, param_reads));
                }
                IrOp::Bytecode(Instruction::ToObject) => {}
                _ => return SymVal::Unknown,
            }
        }
        cur.unwrap_or(SymVal::Unknown)
    }

    fn derive_child_closure_syms(
        &self,
        mod_id: ModuleId,
        child_fn_id: FunctionId,
        arg_syms: &[SymVal],
        local_syms: &[SymVal],
    ) -> BTreeMap<u16, SymVal> {
        let mut map = BTreeMap::new();
        let Some(cfunc) = self.prog.modules[mod_id].tree.functions.get(child_fn_id) else {
            return map;
        };
        for (idx, cv) in cfunc.closure_variables.iter().enumerate() {
            let Ok(cv_u16) = u16::try_from(idx) else {
                break;
            };
            let resolved = match cv.source {
                ClosureSource::ParentArgument(pa) => arg_syms.get(usize::from(pa)).cloned(),
                ClosureSource::ParentLocal(pl) => local_syms.get(usize::from(pl)).cloned(),
                ClosureSource::ParentClosure(pc) => self
                    .closure_env_stack
                    .last()
                    .and_then(|m| m.get(&pc))
                    .cloned(),
                _ => None,
            };
            if let Some(sv) = resolved
                && !matches!(sv, SymVal::Unknown)
            {
                map.insert(cv_u16, sv);
            }
        }
        map
    }

    fn step_get_field(
        &self,
        base: SymVal,
        fname: &str,
        handler_prop_names: &BTreeSet<String>,
        param_reads: &mut [BTreeSet<ModelPath>],
    ) -> SymVal {
        match base {
            SymVal::PropsDict {
                props,
                has_type_annot,
            } => {
                if handler_prop_names.contains(fname) {
                    return SymVal::HandlerProp(fname.to_owned());
                }
                if let Some((sv, pre_reads)) = props.get(fname) {
                    if let Some(r0) = param_reads.first_mut() {
                        for rp in pre_reads {
                            r0.insert(rp.clone());
                        }
                    }
                    return sv.clone();
                }
                if !has_type_annot {
                    if let Some(r0) = param_reads.first_mut() {
                        r0.insert(ModelPath::Field(Vec::new()));
                    }
                    return SymVal::Unknown;
                }
                SymVal::Scalar
            }
            SymVal::ModelSlice {
                param_idx,
                domain_id,
                mut fields,
                ty,
                is_array_elem,
            } => {
                if fields.is_empty() && handler_prop_names.contains(fname) {
                    return SymVal::HandlerProp(fname.to_owned());
                }
                if matches!(ty, Some(ModelType::Array(_))) && fname == "length" {
                    if usize::from(param_idx) < param_reads.len() {
                        param_reads[usize::from(param_idx)]
                            .insert(ModelPath::ArrayStructure(fields));
                    }
                    return SymVal::Scalar;
                }
                let next_ty = ty
                    .as_ref()
                    .and_then(|t| self.layout.resolve_single_field(t, fname));
                fields.push(fname.to_owned());
                if usize::from(param_idx) < param_reads.len() && !is_array_elem {
                    if matches!(next_ty, Some(ModelType::Array(_))) {
                        param_reads[usize::from(param_idx)]
                            .insert(ModelPath::ArrayStructure(fields.clone()));
                        param_reads[usize::from(param_idx)]
                            .insert(ModelPath::ArrayElements(fields.clone()));
                    } else {
                        param_reads[usize::from(param_idx)]
                            .insert(ModelPath::Field(fields.clone()));
                    }
                }
                if next_ty.as_ref().is_some_and(ModelType::is_scalar_or_string) {
                    SymVal::Scalar
                } else {
                    SymVal::ModelSlice {
                        param_idx,
                        domain_id,
                        fields,
                        ty: next_ty,
                        is_array_elem,
                    }
                }
            }
            SymVal::Global(g) => SymVal::GlobalMethod {
                global: g,
                method: fname.to_owned(),
            },
            SymVal::Symbol(ResolvedSymbol::Namespace(ns_mod)) => self
                .prog
                .modules
                .get(ns_mod)
                .and_then(|m| m.value_exports.get(fname).copied())
                .map_or(SymVal::Unknown, SymVal::Symbol),
            SymVal::Symbol(ResolvedSymbol::Port(pidx)) => SymVal::PortMember {
                port_idx: pidx,
                member_name: fname.to_owned(),
            },
            SymVal::Union(items) => {
                let mut acc = SymVal::Unknown;
                for item in items {
                    let stepped = self.step_get_field(item, fname, handler_prop_names, param_reads);
                    acc = join_sym_val(acc, stepped);
                }
                acc
            }
            _ => SymVal::Unknown,
        }
    }

    /// Walk `wpath` (+ optional `leaf_field`) from `layout.root_type`, recording element-domain writes
    /// for EVERY array element domain crossed along the path (handles both 1D `rows[i].meta.badge`
    /// and 2D `groups[g].items[j].title`!).
    fn collect_ancestor_elem_domain_writes(
        &self,
        wpath: &[String],
        leaf_field: Option<&str>,
        out: &mut Vec<(DomainId, ModelPath)>,
    ) {
        let Some(mut cur_ty) = self.layout.root_type.clone() else {
            return;
        };
        let mut full: Vec<&str> = wpath.iter().map(String::as_str).collect();
        if let Some(lf) = leaf_field {
            full.push(lf);
        }
        for (i, seg) in full.iter().enumerate() {
            let Some(next) = self.layout.resolve_single_field(&cur_ty, seg) else {
                break;
            };
            if let ModelType::Array(inner) = next {
                let rem: Vec<String> = full[(i + 1)..].iter().map(|s| (*s).to_owned()).collect();
                if let Some(&edom) = self.layout.elem_type_to_domain.get(inner.as_ref()) {
                    let mp = if rem.is_empty() {
                        ModelPath::Field(Vec::new())
                    } else {
                        ModelPath::Field(rem.clone())
                    };
                    let pair = (edom, mp);
                    if !out.contains(&pair) {
                        out.push(pair);
                    }
                    // Also mark nested arrays inside this element domain (e.g. `Group.items`)
                    if let Some(first_rem) = rem.first()
                        && matches!(
                            self.layout.resolve_single_field(inner.as_ref(), first_rem),
                            Some(ModelType::Array(_))
                        )
                    {
                        let ep = (edom, ModelPath::ArrayElements(vec![first_rem.clone()]));
                        if !out.contains(&ep) {
                            out.push(ep);
                        }
                    }
                }
                cur_ty = *inner;
            } else {
                cur_ty = next;
            }
        }
        // If the written target itself contains nested arrays (e.g. `m.rows = newRows`, `m.sub = newSub`,
        // or root `Field([])`), mark all descendant element domains dirty so surviving `<For>` rows re-patch!
        let mut visited = BTreeSet::new();
        self.collect_descendant_elem_domains(&cur_ty, &mut visited, out);
    }

    fn collect_descendant_elem_domains(
        &self,
        ty: &ModelType,
        visited: &mut BTreeSet<crate::engine::compiler::ui::model::ModelStructId>,
        out: &mut Vec<(DomainId, ModelPath)>,
    ) {
        match ty {
            ModelType::Array(inner) => {
                if let Some(&edom) = self.layout.elem_type_to_domain.get(inner.as_ref()) {
                    let pair = (edom, ModelPath::Field(Vec::new()));
                    if !out.contains(&pair) {
                        out.push(pair);
                    }
                }
                self.collect_descendant_elem_domains(inner, visited, out);
            }
            ModelType::Struct(sid) => {
                if !visited.insert(*sid) {
                    return;
                }
                if let Some(st) = self.layout.structs.get(*sid) {
                    for f in &st.fields {
                        self.collect_descendant_elem_domains(&f.ty, visited, out);
                    }
                }
            }
            ModelType::DiscriminatedUnion { variants, .. } => {
                for (_, sid) in variants {
                    self.collect_descendant_elem_domains(&ModelType::Struct(*sid), visited, out);
                }
            }
            ModelType::Nullable(inner) => {
                self.collect_descendant_elem_domains(inner, visited, out);
            }
            ModelType::Number
            | ModelType::Boolean
            | ModelType::String
            | ModelType::StringEnum(_)
            | ModelType::Shared
            | ModelType::PermissivePlain => {}
        }
    }

    fn record_value_stored_in_container(
        &mut self,
        val: &SymVal,
        role: ScanRole,
        mod_id: ModuleId,
        pc_off: usize,
        alloc_store_count: &mut BTreeMap<usize, usize>,
    ) {
        if let SymVal::FreshObject {
            alloc_id,
            from_ordinary_call,
        } = val
            && matches!(role, ScanRole::Init | ScanRole::Tx { .. })
        {
            if *from_ordinary_call {
                let sp = self.prog.span_at_offset(mod_id, pc_off);
                self.prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI110",
                    self.strict_mode,
                    sp,
                    "Value returned by an ordinary module may already be shared (`rc > 1`) and cannot enter the linear model directly.",
                    "Wrap the value in `pack<T>(val)` (or store it in a `Shared<T>` field via `share(val)`).",
                ));
            } else {
                let c = alloc_store_count.entry(*alloc_id).or_insert(0);
                *c += 1;
                if *c >= 2 {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI110",
                        self.strict_mode,
                        sp,
                        "Non-scalar object or array reference is stored in two linear model slots (`rc > 1`).",
                        "Construct a distinct literal or call `clone(value)` explicitly for the second slot.",
                    ));
                }
            }
        }
    }

    fn handle_property_write(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        op_idx: usize,
        pc_off: usize,
        role: ScanRole,
        base: &SymVal,
        field: Option<&str>,
        val: &SymVal,
        is_conditional: bool,
        tx_writes: &mut (
            BTreeSet<ModelPath>,
            BTreeSet<ModelPath>,
            Vec<(DomainId, ModelPath)>,
        ),
        alloc_store_count: &mut BTreeMap<usize, usize>,
    ) {
        if let SymVal::Union(items) = base {
            for item in items {
                self.handle_property_write(
                    mod_id,
                    fn_id,
                    op_idx,
                    pc_off,
                    role,
                    item,
                    field,
                    val,
                    true,
                    tx_writes,
                    alloc_store_count,
                );
            }
            return;
        }
        match base {
            SymVal::Workspace(bid) => {
                if matches!(role, ScanRole::Tx { .. }) {
                    let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                    self.active_tx_write_sites.push(TxWriteSite {
                        op_idx,
                        pc_off,
                        op_range,
                        paths: vec![ModelPath::Buffer(*bid)],
                        elem_domain_writes: Vec::new(),
                        kind: TxWriteKind::BufferWrite {
                            buffer_id: *bid,
                            via_helper: false,
                        },
                        in_branch: is_conditional,
                    });
                } else if matches!(role, ScanRole::Helper) {
                    tx_writes.0.insert(ModelPath::Buffer(*bid));
                }
            }
            SymVal::ModelSlice {
                param_idx,
                fields,
                ty,
                is_array_elem,
                ..
            } => {
                if matches!(
                    role,
                    ScanRole::View { .. } | ScanRole::EventHandler { .. } | ScanRole::Subscriptions
                ) {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI311",
                        self.strict_mode,
                        sp,
                        "Cannot mutate model state through a read-only `Focus`.",
                        "Dispatch a `tx(...)` from an event handler or subscription to update `Model`.",
                    ));
                    return;
                }
                if matches!(role, ScanRole::Tx { .. }) {
                    self.record_value_stored_in_container(
                        val,
                        role,
                        mod_id,
                        pc_off,
                        alloc_store_count,
                    );
                    let mut wpath = fields.clone();
                    let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                    let mut site_paths = Vec::new();
                    let mut site_elem_writes = Vec::new();
                    let (kind, site_in_branch) = if *is_array_elem {
                        site_paths.push(ModelPath::ArrayElements(wpath.clone()));
                        if let (Some(f), Some(et)) = (field, ty)
                            && let Some(&edom) = self.layout.elem_type_to_domain.get(et)
                        {
                            let pair = (edom, ModelPath::Field(vec![f.to_owned()]));
                            if !site_elem_writes.contains(&pair) {
                                site_elem_writes.push(pair);
                            }
                        }
                        self.collect_ancestor_elem_domain_writes(
                            &wpath,
                            field,
                            &mut site_elem_writes,
                        );
                        (
                            TxWriteKind::ArrayIndexWrite {
                                arr_chain: wpath,
                                elem_field: field.map(ToOwned::to_owned),
                            },
                            is_conditional,
                        )
                    } else if let Some(f) = field {
                        if matches!(ty, Some(ModelType::Array(_))) && f == "length" {
                            site_paths.push(ModelPath::ArrayStructure(wpath.clone()));
                            site_paths.push(ModelPath::ArrayElements(wpath.clone()));
                            (TxWriteKind::ArrayLengthWrite { arr_chain: wpath }, false)
                        } else {
                            let is_top = wpath.is_empty();
                            wpath.push(f.to_owned());
                            self.collect_ancestor_elem_domain_writes(
                                &wpath,
                                None,
                                &mut site_elem_writes,
                            );
                            site_paths.push(ModelPath::Field(wpath.clone()));
                            let kind = if is_top {
                                TxWriteKind::FieldWrite {
                                    field: f.to_owned(),
                                }
                            } else {
                                TxWriteKind::NestedFieldWrite { chain: wpath }
                            };
                            (kind, is_conditional)
                        }
                    } else {
                        site_paths.push(ModelPath::ArrayElements(wpath.clone()));
                        self.collect_ancestor_elem_domain_writes(
                            &wpath,
                            None,
                            &mut site_elem_writes,
                        );
                        (
                            TxWriteKind::ArrayIndexWrite {
                                arr_chain: wpath,
                                elem_field: None,
                            },
                            is_conditional,
                        )
                    };
                    self.active_tx_write_sites.push(TxWriteSite {
                        op_idx,
                        pc_off,
                        op_range,
                        paths: site_paths,
                        elem_domain_writes: site_elem_writes,
                        kind,
                        in_branch: site_in_branch,
                    });
                } else if matches!(role, ScanRole::Helper) {
                    let pi = usize::from(*param_idx);
                    let mut wpath = fields.clone();
                    let mut extra_ed = Vec::new();
                    if *is_array_elem {
                        if let (Some(f), Some(et)) = (field, ty)
                            && let Some(&edom) = self.layout.elem_type_to_domain.get(et)
                        {
                            extra_ed.push((edom, ModelPath::Field(vec![f.to_owned()])));
                        }
                        self.collect_ancestor_elem_domain_writes(&wpath, field, &mut extra_ed);
                    } else if let Some(f) = field {
                        if !(matches!(ty, Some(ModelType::Array(_))) && f == "length") {
                            let mut wp2 = wpath.clone();
                            wp2.push(f.to_owned());
                            self.collect_ancestor_elem_domain_writes(&wp2, None, &mut extra_ed);
                        }
                    } else {
                        self.collect_ancestor_elem_domain_writes(&wpath, None, &mut extra_ed);
                    }
                    if let Some(ref mut hout) = self.active_helper_scan {
                        if hout.first_mutation_site.is_none() {
                            let label = field.unwrap_or("[index]").to_owned();
                            hout.first_mutation_site = Some((mod_id, pc_off, label));
                        }
                        if pi < hout.param_writes.len() {
                            for pair in extra_ed {
                                if !hout.param_elem_domain_writes[pi].contains(&pair) {
                                    hout.param_elem_domain_writes[pi].push(pair);
                                }
                            }
                            if *is_array_elem {
                                hout.param_writes[pi]
                                    .insert(ModelPath::ArrayElements(wpath.clone()));
                            } else if let Some(f) = field {
                                if matches!(ty, Some(ModelType::Array(_))) && f == "length" {
                                    hout.param_writes[pi]
                                        .insert(ModelPath::ArrayStructure(wpath.clone()));
                                    hout.param_writes[pi].insert(ModelPath::ArrayElements(wpath));
                                } else {
                                    wpath.push(f.to_owned());
                                    hout.param_writes[pi].insert(ModelPath::Field(wpath));
                                }
                            } else {
                                hout.param_writes[pi].insert(ModelPath::ArrayElements(wpath));
                            }
                        }
                    }
                }
            }
            SymVal::LocalTransient => {
                // `ui.selected = m.items[0]` (`PUI312` speed)
                if let SymVal::ModelSlice { ty, .. } = val
                    && ty.as_ref().is_none_or(ModelType::is_linear_heap)
                {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI312",
                        self.strict_mode,
                        sp,
                        "Storing a non-scalar `Focus` model reference in `local(...)` transient state escapes the view borrow.",
                        "Store a scalar ID or key in `local(...)` and look up the item during `view` with `find(...)`.",
                    ));
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn handle_direct_call(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        caller_name: &str,
        op_idx: usize,
        pc_off: usize,
        role: ScanRole,
        callee: SymVal,
        args: &[SymVal],
        _arg_syms: &[SymVal],
        _local_syms: &[SymVal],
        helpers: &[HelperSummary],
        param_reads: &mut [BTreeSet<ModelPath>],
        buffer_reads: &mut BTreeSet<u16>,
        impure_site: &mut Option<(ModuleId, usize, String)>,
        mut tx_writes: Option<&mut (
            BTreeSet<ModelPath>,
            BTreeSet<ModelPath>,
            Vec<(DomainId, ModelPath)>,
        )>,
        local_fields: &mut Vec<(String, LocalFieldKind)>,
        next_alloc_id: &mut usize,
        composed_sub_txs: &mut Vec<(usize, Vec<String>, bool, usize)>,
    ) -> SymVal {
        if let SymVal::Union(callees) = callee {
            let mut acc = SymVal::Unknown;
            for c in callees {
                let r = self.handle_direct_call(
                    mod_id,
                    fn_id,
                    caller_name,
                    op_idx,
                    pc_off,
                    role,
                    c,
                    args,
                    _arg_syms,
                    _local_syms,
                    helpers,
                    param_reads,
                    buffer_reads,
                    impure_site,
                    tx_writes.as_deref_mut(),
                    local_fields,
                    next_alloc_id,
                    composed_sub_txs,
                );
                acc = join_sym_val(acc, r);
            }
            return acc;
        }
        if matches!(role, ScanRole::EventHandler { .. })
            && self.prog.modules[mod_id].role == ModuleRole::App
            && compute_reachable_from_await(&self.prog.modules[mod_id].tree.functions[fn_id].ops)
                .get(op_idx)
                .copied()
                .unwrap_or(false)
            && args.iter().any(sym_has_any_model_slice)
        {
            let sp = self.prog.span_at_offset(mod_id, pc_off);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI312",
                sp,
                "Borrowed `Focus<T>` cannot be used after `await` in an `async` event handler because later ticks may have mutated or unmounted the target.",
                "Dispatch transactions using scalar arguments snapshotted before `await`, or use `fx.request(...)` inside `tx(...)`.",
            ));
        }

        match callee {
            SymVal::Closure(cfid, c_env) => {
                if matches!(role, ScanRole::EventHandler { .. } | ScanRole::View { .. })
                    && self.closure_env_stack.len() < 16
                {
                    let mut c_reads = vec![BTreeSet::new(); param_reads.len().max(1)];
                    let mut c_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
                    let mut c_c = BTreeSet::new();
                    let mut c_l = Vec::new();
                    let mut c_v = 0usize;
                    self.closure_env_stack.push(c_env);
                    self.pending_closure_call_args = Some(args.to_vec());
                    self.scan_function_ir(
                        mod_id,
                        cfid,
                        caller_name,
                        role,
                        0,
                        None,
                        helpers,
                        &mut c_reads,
                        buffer_reads,
                        impure_site,
                        &mut c_w,
                        &mut c_c,
                        &mut c_l,
                        &mut c_v,
                    );
                    self.pending_closure_call_args = None;
                    self.closure_env_stack.pop();
                    for (dst, src) in param_reads.iter_mut().zip(c_reads) {
                        dst.extend(src);
                    }
                }
                SymVal::Unknown
            }
            SymVal::Global(g) => {
                if matches!(role, ScanRole::EventHandler { .. })
                    && self.prog.modules[mod_id].role == ModuleRole::App
                    && args.iter().any(sym_has_linear_non_scalar_slice)
                {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI312",
                        sp,
                        format!(
                            "Global function `{g}(...)` cannot receive a non-scalar `Focus` object or array inside an event handler."
                        ),
                        "Pass primitive scalar properties or move the logic inside `tx((d) => ...)`.",
                    ));
                }
                if is_impure_global_call(&g, None) && impure_site.is_none() {
                    *impure_site = Some((mod_id, pc_off, format!("`{g}(...)`")));
                }
                SymVal::Unknown
            }
            SymVal::HandlerProp(pname) => {
                if matches!(role, ScanRole::View { .. }) {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI403",
                        self.strict_mode,
                        sp,
                        format!(
                            "Handler prop `{pname}` cannot be invoked directly during view rendering."
                        ),
                        format!("Bind it to an event attribute (`onPress={{props.{pname}}}`)."),
                    ));
                }
                SymVal::Unknown
            }
            SymVal::Symbol(ResolvedSymbol::Tx(target_tid)) => {
                // `PUI402`: calling `tx` directly in view body!
                if matches!(role, ScanRole::View { .. }) {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    let tx_name = &self.prog.txs[target_tid].local_name;
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI402",
                        self.strict_mode,
                        sp,
                        format!(
                            "Transaction `{tx_name}` cannot be dispatched directly during view rendering."
                        ),
                        format!("Wrap the call in an event handler (`onPress={{() => {tx_name}(m)}}`)."),
                    ));
                }
                // Record synchronous sub-transaction composition inside `tx` OR `Draft` helper!
                if let Some(first_arg) = args.first() {
                    let mut slices = Vec::new();
                    collect_model_slices_from_sym(first_arg, &mut slices);
                    for sl in slices {
                        if let SymVal::ModelSlice {
                            param_idx,
                            fields,
                            is_array_elem,
                            ..
                        } = sl
                        {
                            if matches!(role, ScanRole::Tx { .. }) {
                                let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                                let site_idx = self.active_tx_write_sites.len();
                                self.active_tx_write_sites.push(TxWriteSite {
                                    op_idx,
                                    pc_off,
                                    op_range,
                                    paths: Vec::new(),
                                    elem_domain_writes: Vec::new(),
                                    kind: TxWriteKind::SubTxCall {
                                        sub_tx_id: target_tid,
                                        prefix: fields.clone(),
                                        is_array_elem: *is_array_elem,
                                    },
                                    in_branch: true,
                                });
                                composed_sub_txs.push((
                                    target_tid,
                                    fields.clone(),
                                    *is_array_elem,
                                    site_idx,
                                ));
                            } else if matches!(role, ScanRole::Helper)
                                && let Some(ref mut hout) = self.active_helper_scan
                            {
                                let entry = (
                                    usize::from(*param_idx),
                                    target_tid,
                                    fields.clone(),
                                    *is_array_elem,
                                );
                                if !hout.calls_sub_tx.contains(&entry) {
                                    hout.calls_sub_tx.push(entry);
                                }
                                if hout.first_mutation_site.is_none() {
                                    hout.first_mutation_site = Some((
                                        mod_id,
                                        pc_off,
                                        self.prog.txs[target_tid].local_name.clone(),
                                    ));
                                }
                            }
                        }
                    }
                }
                if matches!(role, ScanRole::EventHandler { .. })
                    && self.prog.modules[mod_id].role == ModuleRole::App
                    && args.iter().skip(1).any(sym_has_linear_non_scalar_slice)
                {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    let tx_name = &self.prog.txs[target_tid].local_name;
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI312",
                        sp,
                        format!(
                            "Transaction `{tx_name}` argument cannot capture a non-scalar `Focus` object or array from `view()`."
                        ),
                        "Pass scalar IDs/indices/strings as transaction arguments and read the object from `d` inside `tx((d, ...) => ...)`.",
                    ));
                }
                SymVal::Scalar
            }
            SymVal::Symbol(ResolvedSymbol::Component(cid)) => {
                // `PUI330`: calling a component directly as a function instead of JSX (`<Comp />`)
                if self.prog.modules[mod_id].role == ModuleRole::App {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    let cname = self.prog.components[cid].local_name.clone();
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI330",
                        sp,
                        format!(
                            "Component `{cname}` cannot be called as an ordinary function; elements are not runtime values."
                        ),
                        format!("Render `<{cname} ... />` in JSX instead."),
                    ));
                }
                SymVal::Unknown
            }
            SymVal::Symbol(ResolvedSymbol::Helper(hid)) => {
                let h = self.prog.helpers[hid].clone();
                if matches!(role, ScanRole::Tx { .. }) && h.role == ModuleRole::App {
                    self.tx_called_helpers.insert(hid);
                }
                if h.role == ModuleRole::Ordinary {
                    // `D18` Ordinary module outlet!
                    // Check `PUI111` (speed): handing a linear model object (`is_linear_heap()`) to ordinary code!
                    let mut dep_paths = Vec::new();
                    for arg in args {
                        if let SymVal::ModelSlice {
                            ty,
                            fields,
                            param_idx,
                            ..
                        } = arg
                        {
                            let mp = ModelPath::Field(fields.clone());
                            dep_paths.push(mp.display_name());
                            if usize::from(*param_idx) < param_reads.len() {
                                param_reads[usize::from(*param_idx)].insert(mp);
                            }
                            if ty.as_ref().is_none_or(ModelType::is_linear_heap) {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::for_code(
                                    "PUI111",
                                    self.strict_mode,
                                    sp,
                                    format!(
                                        "Linear model slice passed directly to ordinary module function `{}`.",
                                        h.local_name
                                    ),
                                    "Pass scalars/strings, declare the field as `Shared<T>`, or copy once via `share(slice)`.",
                                ));
                                if matches!(role, ScanRole::Helper)
                                    && let Some(ref mut hout) = self.active_helper_scan
                                {
                                    hout.may_write_unknown = true;
                                }
                            }
                        }
                    }
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.ordinary_calls.push(OrdinaryCallReportEntry {
                        callee: h.local_name.clone(),
                        module: self.prog.modules[h.module_id].logical_path.clone(),
                        dependent_paths: dep_paths,
                        file: sp.file,
                        line: sp.start_line,
                        col: sp.start_col,
                    });
                    let aid = *next_alloc_id;
                    *next_alloc_id += 1;
                    return SymVal::FreshObject {
                        alloc_id: aid,
                        from_ordinary_call: true,
                    };
                }

                // Record helper-to-helper call edge during `compute_helper_summaries` for transitive read/write propagation!
                if matches!(role, ScanRole::Helper) && h.role == ModuleRole::App {
                    let mut arg_maps = Vec::new();
                    for (ai, arg) in args.iter().enumerate() {
                        let mut slices = Vec::new();
                        collect_model_slices_from_sym(arg, &mut slices);
                        for sl in slices {
                            if let SymVal::ModelSlice {
                                param_idx,
                                fields,
                                is_array_elem,
                                ty,
                                ..
                            } = sl
                            {
                                arg_maps.push(HelperCallEdgeArg {
                                    callee_param: ai,
                                    caller_param: usize::from(*param_idx),
                                    prefix: fields.clone(),
                                    is_array_elem: *is_array_elem,
                                    arg_ty: ty.clone(),
                                });
                            }
                        }
                    }
                    if !arg_maps.is_empty()
                        && let Some(ref mut hout) = self.active_helper_scan
                    {
                        hout.call_edges.push(HelperCallEdge {
                            callee_hid: hid,
                            arg_maps,
                        });
                    }
                }

                // Framework `perceus-ui/nav` mutations (`push`, `pop`, `replace`, `resetTo`) mutate `entries` & `nextKey`!
                if h.role == ModuleRole::Framework
                    && matches!(
                        h.local_name.as_str(),
                        "push" | "pop" | "replace" | "resetTo"
                    )
                    && let Some(first_arg) = args.first()
                {
                    let mut slices = Vec::new();
                    collect_model_slices_from_sym(first_arg, &mut slices);
                    for sl in slices {
                        if let SymVal::ModelSlice {
                            param_idx, fields, ..
                        } = sl
                        {
                            let mut entries_p = fields.clone();
                            entries_p.push("entries".to_owned());
                            let mut nk_p = fields.clone();
                            nk_p.push("nextKey".to_owned());
                            if matches!(role, ScanRole::Tx { .. }) {
                                let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                                self.active_tx_write_sites.push(TxWriteSite {
                                    op_idx,
                                    pc_off,
                                    op_range,
                                    paths: vec![
                                        ModelPath::Field(nk_p),
                                        ModelPath::ArrayStructure(entries_p.clone()),
                                        ModelPath::ArrayElements(entries_p),
                                    ],
                                    elem_domain_writes: Vec::new(),
                                    kind: TxWriteKind::NavHelperCall {
                                        nav_chain: fields.clone(),
                                        method: h.local_name.clone(),
                                    },
                                    in_branch: true,
                                });
                            } else if matches!(role, ScanRole::Helper)
                                && let Some(ref mut hout) = self.active_helper_scan
                            {
                                let pi = usize::from(*param_idx);
                                if pi < hout.param_writes.len() {
                                    hout.param_writes[pi].insert(ModelPath::Field(nk_p));
                                    hout.param_writes[pi]
                                        .insert(ModelPath::ArrayStructure(entries_p.clone()));
                                    hout.param_writes[pi]
                                        .insert(ModelPath::ArrayElements(entries_p));
                                }
                                if hout.first_mutation_site.is_none() {
                                    hout.first_mutation_site =
                                        Some((mod_id, pc_off, h.local_name.clone()));
                                }
                            }
                        }
                    }
                }

                // Propagate helper `param_reads`, `param_writes`, `param_elem_domain_writes`, `calls_sub_tx`,
                // `buffer_reads`, `buffer_writes`, and `impure_site`!
                if let Some(hs) = helpers.get(hid) {
                    for b in &hs.buffer_reads {
                        buffer_reads.insert(*b);
                    }
                    if !hs.is_pure && impure_site.is_none() {
                        *impure_site = hs.impure_site.clone();
                    }
                    if !hs.buffer_writes.is_empty() {
                        if matches!(role, ScanRole::View { .. }) && impure_site.is_none() {
                            *impure_site = Some((
                                mod_id,
                                pc_off,
                                "mutating numeric `buffer` workspace".to_owned(),
                            ));
                        } else if matches!(role, ScanRole::Tx { .. }) {
                            let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                            for &bw in &hs.buffer_writes {
                                self.active_tx_write_sites.push(TxWriteSite {
                                    op_idx,
                                    pc_off,
                                    op_range: op_range.clone(),
                                    paths: vec![ModelPath::Buffer(bw)],
                                    elem_domain_writes: Vec::new(),
                                    kind: TxWriteKind::BufferWrite {
                                        buffer_id: bw,
                                        via_helper: true,
                                    },
                                    in_branch: false,
                                });
                            }
                        }
                    }
                    for (ai, arg) in args.iter().enumerate() {
                        let mut slices = Vec::new();
                        collect_model_slices_from_sym(arg, &mut slices);
                        for sl in slices {
                            let SymVal::ModelSlice {
                                param_idx,
                                fields,
                                is_array_elem,
                                ty,
                                ..
                            } = sl
                            else {
                                continue;
                            };
                            // Propagate reads
                            if let Some(h_preads) = hs.param_reads.get(ai)
                                && usize::from(*param_idx) < param_reads.len()
                            {
                                if h_preads.is_empty() {
                                    param_reads[usize::from(*param_idx)]
                                        .insert(ModelPath::Field(fields.clone()));
                                } else {
                                    for rp in h_preads {
                                        let mapped = if *is_array_elem {
                                            ModelPath::ArrayElements(fields.clone())
                                        } else {
                                            prefix_model_path(fields, rp)
                                        };
                                        param_reads[usize::from(*param_idx)].insert(mapped);
                                    }
                                }
                            }
                            // Reject calling a mutating helper on read-only `Focus` (`PUI311`)!
                            if matches!(
                                role,
                                ScanRole::View { .. }
                                    | ScanRole::EventHandler { .. }
                                    | ScanRole::Subscriptions
                            ) && hs.param_writes.get(ai).is_some_and(|w| !w.is_empty())
                            {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::for_code(
                                    "PUI311",
                                    self.strict_mode,
                                    sp,
                                    format!(
                                        "Helper `{}` mutates its parameter and cannot be called on a read-only `Focus`.",
                                        h.local_name
                                    ),
                                    "Mutate state only inside `tx(...)`.",
                                ));
                            }
                            // Propagate helper writes & element-domain writes & sub-tx calls into `tx`!
                            if matches!(role, ScanRole::Tx { .. }) {
                                let helper_mutates =
                                    hs.param_writes.get(ai).is_some_and(|w| !w.is_empty())
                                        || hs
                                            .param_elem_domain_writes
                                            .get(ai)
                                            .is_some_and(|ew| !ew.is_empty())
                                        || hs.calls_sub_tx.iter().any(|(c_pi, ..)| *c_pi == ai)
                                        || !hs.buffer_writes.is_empty()
                                        || hs.may_write_unknown;
                                if helper_mutates && h.role == ModuleRole::App {
                                    self.active_tx_has_uncovered_calls = true;
                                }
                                let mut site_paths = Vec::new();
                                let mut site_elem_writes = Vec::new();
                                if let Some(h_pwrites) = hs.param_writes.get(ai) {
                                    for wp in h_pwrites {
                                        if *is_array_elem {
                                            let mp = ModelPath::ArrayElements(fields.clone());
                                            if !site_paths.contains(&mp) {
                                                site_paths.push(mp);
                                            }
                                            if let Some(et) = ty
                                                && let Some(&edom) =
                                                    self.layout.elem_type_to_domain.get(et)
                                            {
                                                let pair = (edom, wp.clone());
                                                if !site_elem_writes.contains(&pair) {
                                                    site_elem_writes.push(pair);
                                                }
                                            }
                                            self.collect_ancestor_elem_domain_writes(
                                                fields,
                                                None,
                                                &mut site_elem_writes,
                                            );
                                        } else {
                                            let prefixed = prefix_model_path(fields, wp);
                                            let anc_fields = match &prefixed {
                                                ModelPath::ArrayElements(ap)
                                                | ModelPath::Field(ap) => Some(ap.clone()),
                                                ModelPath::ArrayStructure(_)
                                                | ModelPath::Buffer(_) => None,
                                            };
                                            if !site_paths.contains(&prefixed) {
                                                site_paths.push(prefixed);
                                            }
                                            if let Some(ap) = anc_fields {
                                                self.collect_ancestor_elem_domain_writes(
                                                    &ap,
                                                    None,
                                                    &mut site_elem_writes,
                                                );
                                            }
                                        }
                                    }
                                }
                                if let Some(h_ew) = hs.param_elem_domain_writes.get(ai) {
                                    for pair in h_ew {
                                        if !site_elem_writes.contains(pair) {
                                            site_elem_writes.push(pair.clone());
                                        }
                                    }
                                }
                                if hs.may_write_unknown {
                                    // Conservative whole-slice dirtying (`Implementation §2.12`)
                                    let whole = if *is_array_elem {
                                        ModelPath::ArrayElements(fields.clone())
                                    } else {
                                        ModelPath::Field(fields.clone())
                                    };
                                    if !site_paths.contains(&whole) {
                                        site_paths.push(whole);
                                    }
                                    self.collect_ancestor_elem_domain_writes(
                                        fields,
                                        None,
                                        &mut site_elem_writes,
                                    );
                                }
                                let has_sub_tx_for_arg =
                                    hs.calls_sub_tx.iter().any(|(c_pi, ..)| *c_pi == ai);
                                if !site_paths.is_empty()
                                    || !site_elem_writes.is_empty()
                                    || has_sub_tx_for_arg
                                    || hs.may_write_unknown
                                {
                                    let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                                    let site_idx = self.active_tx_write_sites.len();
                                    self.active_tx_write_sites.push(TxWriteSite {
                                        op_idx,
                                        pc_off,
                                        op_range,
                                        paths: site_paths,
                                        elem_domain_writes: site_elem_writes,
                                        kind: TxWriteKind::HelperCall {
                                            helper_id: hid,
                                            helper_name: h.local_name.clone(),
                                            may_write_unknown: hs.may_write_unknown,
                                        },
                                        in_branch: true,
                                    });
                                    for &(c_pi, sub_tid, ref sub_fields, sub_is_elem) in
                                        &hs.calls_sub_tx
                                    {
                                        if c_pi == ai {
                                            let mut full_fields = fields.clone();
                                            full_fields.extend(sub_fields.iter().cloned());
                                            composed_sub_txs.push((
                                                sub_tid,
                                                full_fields,
                                                *is_array_elem || sub_is_elem,
                                                site_idx,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // Special case: `top(m.nav)` from `perceus-ui/nav` returns a borrowed `Focus<R>` slice!
                if h.role == ModuleRole::Framework
                    && h.local_name == "top"
                    && let Some(SymVal::ModelSlice {
                        param_idx,
                        domain_id: dom,
                        mut fields,
                        ty,
                        ..
                    }) = args.first().cloned()
                {
                    let entries_ty = ty
                        .as_ref()
                        .and_then(|t| self.layout.resolve_single_field(t, "entries"));
                    let route_ty = match entries_ty {
                        Some(ModelType::Array(elem)) => {
                            self.layout.resolve_single_field(&elem, "route")
                        }
                        _ => None,
                    };
                    fields.push("entries".to_owned());
                    if usize::from(param_idx) < param_reads.len() {
                        param_reads[usize::from(param_idx)]
                            .insert(ModelPath::ArrayStructure(fields.clone()));
                        param_reads[usize::from(param_idx)]
                            .insert(ModelPath::ArrayElements(fields.clone()));
                    }
                    return SymVal::ModelSlice {
                        param_idx,
                        domain_id: dom,
                        fields,
                        ty: route_ty,
                        is_array_elem: true,
                    };
                }
                if matches!(role, ScanRole::EventHandler { .. })
                    && self.prog.modules[mod_id].role == ModuleRole::App
                    && h.role != ModuleRole::Framework
                    && args.iter().any(sym_has_linear_non_scalar_slice)
                {
                    let ok_hoist = helpers.get(hid).is_some_and(|hs| {
                        hs.is_pure
                            && hs.is_total_for_handler_hoist
                            && hs.return_scalar_kind.is_some()
                    });
                    if !ok_hoist {
                        let sp = self.prog.span_at_offset(mod_id, pc_off);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI312",
                            sp,
                            format!(
                                "Helper `{}` called on `Focus` inside an event handler must be pure, total (no array indexing or throws), and return a primitive scalar (`number | boolean | string`).",
                                h.local_name
                            ),
                            format!(
                                "Annotate `{}` with a primitive return type (`: number | boolean | string`) and avoid array indexing inside it, or call it at the top of `view()` before JSX.",
                                h.local_name
                            ),
                        ));
                    }
                }
                if helpers
                    .get(hid)
                    .is_some_and(|hs| hs.return_scalar_kind.is_some())
                {
                    return SymVal::Scalar;
                }
                SymVal::Unknown
            }
            SymVal::Symbol(ResolvedSymbol::Intrinsic(ik)) => match ik {
                IntrinsicKind::Update => {
                    if matches!(role, ScanRole::EventHandler { .. })
                        && self.prog.modules[mod_id].role == ModuleRole::App
                        && args.iter().skip(1).any(sym_has_linear_non_scalar_slice)
                    {
                        let sp = self.prog.span_at_offset(mod_id, pc_off);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI312",
                            sp,
                            "Inline `update(...)` callback cannot capture a non-scalar `Focus` object or array.",
                            "Read non-scalar objects through the `Draft` parameter of `update(m, (d) => ...)`.",
                        ));
                    }
                    if matches!(role, ScanRole::View { .. }) {
                        let sp = self.prog.span_at_offset(mod_id, pc_off);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI402",
                            sp,
                            "Inline `update(...)` cannot be dispatched directly during view rendering.",
                            "Wrap the `update(...)` call inside an event handler (`onPress={() => update(m, ...)}`).",
                        ));
                    }
                    SymVal::Scalar
                }
                IntrinsicKind::Share | IntrinsicKind::Pack => {
                    let kind_str = if ik == IntrinsicKind::Share {
                        "share"
                    } else {
                        "pack"
                    };
                    if let Some(SymVal::ModelSlice {
                        param_idx, fields, ..
                    }) = args.first()
                        && usize::from(*param_idx) < param_reads.len()
                    {
                        param_reads[usize::from(*param_idx)]
                            .insert(ModelPath::Field(fields.clone()));
                    }
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.share_pack_crossings.push(CrossingReportEntry {
                        kind: kind_str.to_owned(),
                        context: caller_name.to_owned(),
                        file: sp.file,
                        line: sp.start_line,
                        col: sp.start_col,
                    });
                    SymVal::Scalar
                }
                IntrinsicKind::Encode => {
                    if let Some(SymVal::ModelSlice {
                        param_idx, fields, ..
                    }) = args.first()
                        && usize::from(*param_idx) < param_reads.len()
                    {
                        param_reads[usize::from(*param_idx)]
                            .insert(ModelPath::Field(fields.clone()));
                    }
                    SymVal::Scalar
                }
                IntrinsicKind::Clone | IntrinsicKind::Decode => {
                    if let Some(SymVal::ModelSlice {
                        param_idx, fields, ..
                    }) = args.first()
                        && usize::from(*param_idx) < param_reads.len()
                    {
                        param_reads[usize::from(*param_idx)]
                            .insert(ModelPath::Field(fields.clone()));
                    }
                    let aid = *next_alloc_id;
                    *next_alloc_id += 1;
                    SymVal::FreshObject {
                        alloc_id: aid,
                        from_ordinary_call: false,
                    }
                }
                IntrinsicKind::Local => {
                    self.validate_local_transient_init(mod_id, fn_id, op_idx, pc_off, local_fields);
                    SymVal::LocalTransient
                }
                IntrinsicKind::NextRandom => SymVal::Scalar,
                ik if ik.is_borrow_array_fn() => {
                    // `D19` borrow-only array functions (`some`, `every`, `includes`, `indexOf`, `find`, `findIndex`, `reduce`, `count`, `sum`, `min`, `max`, `select`)!
                    if let Some(SymVal::ModelSlice {
                        param_idx,
                        domain_id: dom,
                        fields,
                        ty,
                        ..
                    }) = args.first()
                    {
                        if usize::from(*param_idx) < param_reads.len() {
                            param_reads[usize::from(*param_idx)]
                                .insert(ModelPath::ArrayStructure(fields.clone()));
                            param_reads[usize::from(*param_idx)]
                                .insert(ModelPath::ArrayElements(fields.clone()));
                        }
                        // Scan predicate/mapper callback closure on `elem_ty` so purity & read checks apply inside `(it) => it.ok`!
                        let elem_ty = match ty {
                            Some(ModelType::Array(el)) => Some((**el).clone()),
                            _ => None,
                        };
                        for cb_arg in args.iter().skip(1) {
                            if let SymVal::Closure(cb_fid, c_env) = cb_arg {
                                let mut cb_reads = vec![BTreeSet::new(); param_reads.len().max(1)];
                                let mut cb_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
                                let mut cb_c = BTreeSet::new();
                                let mut cb_l = Vec::new();
                                let mut cb_v = 0usize;
                                self.closure_env_stack.push(c_env.clone());
                                self.scan_function_ir(
                                    mod_id,
                                    *cb_fid,
                                    caller_name,
                                    role,
                                    *dom,
                                    elem_ty.clone(),
                                    helpers,
                                    &mut cb_reads,
                                    buffer_reads,
                                    impure_site,
                                    &mut cb_w,
                                    &mut cb_c,
                                    &mut cb_l,
                                    &mut cb_v,
                                );
                                self.closure_env_stack.pop();
                                for (pi, creads) in cb_reads.into_iter().enumerate() {
                                    if let Some(dst) = param_reads.get_mut(pi) {
                                        dst.extend(creads);
                                    }
                                }
                            }
                        }
                        if ik == IntrinsicKind::Find
                            && let Some(et) = elem_ty
                        {
                            return SymVal::ModelSlice {
                                param_idx: *param_idx,
                                domain_id: *dom,
                                fields: fields.clone(),
                                ty: Some(ModelType::Nullable(Box::new(et))),
                                is_array_elem: true,
                            };
                        }
                    }
                    SymVal::Scalar
                }
                _ => SymVal::Scalar,
            },
            _ => {
                // Soundness guard: if an indirect/unknown callee receives a `ModelSlice`:
                // - in `View`/`Subscriptions`/`EventHandler`/`Helper`: conservatively mark it read
                // - in `Tx`/`Helper`: conservatively mark that slice's subtree written so dirty bits can never be silently dropped!
                for arg in args {
                    let mut slices = Vec::new();
                    collect_model_slices_from_sym(arg, &mut slices);
                    for sl in slices {
                        if let SymVal::ModelSlice {
                            param_idx,
                            fields,
                            is_array_elem,
                            ..
                        } = sl
                        {
                            let mp = if *is_array_elem {
                                ModelPath::ArrayElements(fields.clone())
                            } else {
                                ModelPath::Field(fields.clone())
                            };
                            let pi = usize::from(*param_idx);
                            if pi < param_reads.len() {
                                param_reads[pi].insert(mp.clone());
                                if *is_array_elem {
                                    param_reads[pi]
                                        .insert(ModelPath::ArrayStructure(fields.clone()));
                                }
                            }
                            if matches!(role, ScanRole::Tx { .. }) {
                                self.active_tx_has_uncovered_calls = true;
                                let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                                let mut site_elem_writes = Vec::new();
                                self.collect_ancestor_elem_domain_writes(
                                    fields,
                                    None,
                                    &mut site_elem_writes,
                                );
                                self.active_tx_write_sites.push(TxWriteSite {
                                    op_idx,
                                    pc_off,
                                    op_range,
                                    paths: vec![mp],
                                    elem_domain_writes: site_elem_writes,
                                    kind: TxWriteKind::UnknownCallWrite,
                                    in_branch: true,
                                });
                            } else if matches!(role, ScanRole::Helper) {
                                let mut extra_ed = Vec::new();
                                self.collect_ancestor_elem_domain_writes(
                                    fields,
                                    None,
                                    &mut extra_ed,
                                );
                                if let Some(ref mut hout) = self.active_helper_scan {
                                    hout.may_write_unknown = true;
                                    if pi < hout.param_writes.len() {
                                        hout.param_writes[pi].insert(mp);
                                        for pair in extra_ed {
                                            if !hout.param_elem_domain_writes[pi].contains(&pair) {
                                                hout.param_elem_domain_writes[pi].push(pair);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                SymVal::Unknown
            }
        }
    }

    fn handle_method_call(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        caller_name: &str,
        op_idx: usize,
        pc_off: usize,
        role: ScanRole,
        receiver: SymVal,
        method: SymVal,
        args: &[SymVal],
        in_loop: bool,
        is_conditional: bool,
        param_reads: &mut [BTreeSet<ModelPath>],
        impure_site: &mut Option<(ModuleId, usize, String)>,
        _tx_writes: &mut (
            BTreeSet<ModelPath>,
            BTreeSet<ModelPath>,
            Vec<(DomainId, ModelPath)>,
        ),
        alloc_store_count: &mut BTreeMap<usize, usize>,
    ) -> SymVal {
        // 0. Direct invocation of handler prop (`props.onAction()`) inside view body (`PUI403`)
        if let SymVal::HandlerProp(pname) = &method {
            if matches!(role, ScanRole::View { .. }) {
                let sp = self.prog.span_at_offset(mod_id, pc_off);
                self.prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI403",
                    self.strict_mode,
                    sp,
                    format!(
                        "Handler prop `{pname}` cannot be invoked directly during view rendering."
                    ),
                    format!("Bind it to an event attribute (`onPress={{props.{pname}}}`)."),
                ));
            }
            return SymVal::Unknown;
        }

        // 1. Global method call (`Date.now()`, `Math.random()`, `JSON.stringify(m)`, `Object.keys(m)`, `console.log(...)`)
        if let SymVal::GlobalMethod {
            global,
            method: mname,
        } = &method
        {
            if matches!(role, ScanRole::EventHandler { .. })
                && self.prog.modules[mod_id].role == ModuleRole::App
                && args.iter().any(sym_has_linear_non_scalar_slice)
            {
                let sp = self.prog.span_at_offset(mod_id, pc_off);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI312",
                    sp,
                    format!(
                        "`{global}.{mname}(...)` cannot receive a non-scalar `Focus` object or array inside an event handler."
                    ),
                    "Pass primitive scalar properties or move the logic inside `tx((d) => ...)`.",
                ));
            }
            if is_impure_global_call(global, Some(mname)) && impure_site.is_none() {
                *impure_site = Some((mod_id, pc_off, format!("`{global}.{mname}(...)`")));
            }
            if matches!(
                (global.as_str(), mname.as_str()),
                ("JSON", "stringify")
                    | (
                        "Object",
                        "keys"
                            | "values"
                            | "entries"
                            | "assign"
                            | "freeze"
                            | "seal"
                            | "getOwnPropertyNames"
                    )
                    | ("Reflect", _)
            ) && let Some(SymVal::ModelSlice { ty, .. }) = args.first()
                && ty.as_ref().is_none_or(ModelType::is_linear_heap)
            {
                let sp = self.prog.span_at_offset(mod_id, pc_off);
                self.prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI120",
                    self.strict_mode,
                    sp,
                    format!(
                        "`{global}.{mname}(...)` on a linear model slice inflates `PackedStruct` layout."
                    ),
                    "Use `encode(m)` for serialization, or declare the field as `Shared<T>` for arbitrary reflection.",
                ));
            }
            return SymVal::Scalar;
        }

        // 2. `fx.send(...)` / `fx.request(...)` / `fx.run(...)` (`PUI601` withdrawn: `fx.run` is allowed)
        if let SymVal::FxMethod(mname) = &method {
            if mname == "run" {
                // Check `PUI215` if the closure passed to `fx.run(cb)` captures the transaction's `Draft`!
                if let Some(SymVal::Closure(cb_fid, _)) = args.first()
                    && self.closure_captures_param0(mod_id, *cb_fid)
                {
                    let sp2 = self.prog.span_at_offset(mod_id, pc_off);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI215",
                        self.strict_mode,
                        sp2,
                        "Callback passed to `fx.run(...)` captures `Draft`, which is revoked before `post()` runs.",
                        "Dispatch a follow-up `tx(...)` instead of using `Draft` after the transaction ends.",
                    ));
                }
            } else if mname == "request"
                && let Some(SymVal::Closure(cb_fid, _)) = args.get(1)
                && self.closure_mutates_captured_param0_directly(mod_id, *cb_fid)
            {
                let sp2 = self.prog.span_at_offset(mod_id, pc_off);
                self.prog.diagnostics.push(UiDiagnostic::for_code(
                    "PUI215",
                    self.strict_mode,
                    sp2,
                    "`fx.request` settlement callback mutates outer `Draft` directly after the transaction has ended.",
                    "Dispatch a second transaction from the callback: `fx.request(req, (res) => finishTx(d, res))`.",
                ));
            }
            return SymVal::Scalar;
        }

        // 3. `sub.every(...)` / `sub.after(...)` / `sub.frame(...)` / `sub.button(...)` / `sub.listen(...)` / `sub.task(...)`
        if let SymVal::SubMethod(mname) = &method {
            if in_loop
                && matches!(
                    mname.as_str(),
                    "every" | "after" | "frame" | "button" | "listen" | "task"
                )
            {
                let expected_opts_pos = match mname.as_str() {
                    "frame" => 1,
                    _ => 2,
                };
                let has_opts = args.len() > expected_opts_pos
                    && self.call_site_has_key_option(mod_id, fn_id, op_idx);
                if !has_opts {
                    let sp = self.prog.span_at_offset(mod_id, pc_off);
                    self.prog.diagnostics.push(UiDiagnostic::note(
                        "PUI610",
                        sp,
                        format!(
                            "`sub.{mname}(...)` in a loop has no `{{ key }}`; subscriptions are told apart by loop position and restart if the list is reordered."
                        ),
                        format!("Pass `{{ key: uniqueId }}` to keep each `sub.{mname}(...)` alive across reorders."),
                    ));
                }
            }
            return SymVal::Scalar;
        }

        // 3b. `PUI330`: `.map((it) => <Row />)` or `.push(<Row />)` on ANY array builds interface as values!
        if self.prog.modules[mod_id].role == ModuleRole::App {
            let mname_any = match &method {
                SymVal::SliceMethod { method, .. } | SymVal::NamedMethod(method) => {
                    Some(method.as_str())
                }
                _ => None,
            };
            if mname_any == Some("map")
                && let Some(SymVal::Closure(cb_fid, _)) = args.first()
                && self.prog.modules[mod_id]
                    .tree
                    .jsx_views
                    .iter()
                    .any(|n| n.owner_function == *cb_fid)
            {
                self.emit_pui330_map_jsx_error(mod_id, *cb_fid, pc_off);
                return SymVal::Unknown;
            }
            if mname_any == Some("push") && args.iter().any(|a| matches!(a, SymVal::JsxElement(_)))
            {
                let sp = self.prog.span_at_offset(mod_id, pc_off);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI330",
                    sp,
                    "JSX elements cannot be pushed into an array; elements are not runtime values.",
                    "Use `<For>`, `<Show>`, or `<Switch>` to describe dynamic lists and branches.",
                ));
                return SymVal::Unknown;
            }
        }

        // 4. Method call on a `ModelSlice` (`Draft` or `Focus`, including CFG `Union`)!
        if let SymVal::SliceMethod {
            slice,
            method: mname,
        } = &method
        {
            let mut slices = Vec::new();
            collect_model_slices_from_sym(slice.as_ref(), &mut slices);
            for sl in slices {
                let SymVal::ModelSlice {
                    param_idx,
                    fields,
                    ty,
                    ..
                } = sl
                else {
                    continue;
                };
                let is_linear = ty.as_ref().is_none_or(ModelType::is_linear_heap);
                let is_array = matches!(ty, Some(ModelType::Array(_)));
                let also_elems_method =
                    matches!(mname.as_str(), "set" | "splice" | "fill" | "copyWithin");
                match role {
                    ScanRole::Tx { .. } => {
                        if (is_array || ty.is_none())
                            && (DRAFT_LINEAR_ARRAY_METHODS.contains(&mname.as_str())
                                || matches!(mname.as_str(), "set" | "move" | "reverse" | "sort"))
                        {
                            for a in args {
                                self.record_value_stored_in_container(
                                    a,
                                    role,
                                    mod_id,
                                    pc_off,
                                    alloc_store_count,
                                );
                            }
                            let op_range = self.lookup_op_range(mod_id, fn_id, op_idx);
                            let mut site_paths = vec![ModelPath::ArrayStructure(fields.clone())];
                            let mut site_elem_writes = Vec::new();
                            if also_elems_method {
                                site_paths.push(ModelPath::ArrayElements(fields.clone()));
                                self.collect_ancestor_elem_domain_writes(
                                    fields,
                                    None,
                                    &mut site_elem_writes,
                                );
                            }
                            self.active_tx_write_sites.push(TxWriteSite {
                                op_idx,
                                pc_off,
                                op_range,
                                paths: site_paths,
                                elem_domain_writes: site_elem_writes,
                                kind: TxWriteKind::ArrayMethod {
                                    arr_chain: fields.clone(),
                                    method: mname.clone(),
                                },
                                in_branch: is_conditional,
                            });
                            if matches!(
                                mname.as_str(),
                                "splice"
                                    | "unshift"
                                    | "shift"
                                    | "insert"
                                    | "removeAt"
                                    | "removeWhere"
                            ) {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.copying_array_ops.push(CopyingArrayOpRecord {
                                    tx_name: caller_name.to_owned(),
                                    operation: mname.clone(),
                                    file: sp.file,
                                    line: sp.start_line,
                                    col: sp.start_col,
                                });
                            }
                        } else if is_linear
                            && is_array
                            && STANDARD_ARRAY_READ_OR_COPY_METHODS.contains(&mname.as_str())
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::for_code(
                                "PUI213",
                                self.strict_mode,
                                sp,
                                format!(
                                    "Standard native array method `.{mname}(...)` on a linear `Draft` array saturates its reference count."
                                ),
                                "Use linear `DraftArray` operations (`push`, `pop`, `removeWhere`, `clear`, `swap`) or an explicit index loop.",
                            ));
                        }
                    }
                    ScanRole::Helper => {
                        if (is_array || ty.is_none())
                            && (MUTATING_ARRAY_METHODS.contains(&mname.as_str())
                                || DRAFT_LINEAR_ARRAY_METHODS.contains(&mname.as_str())
                                || matches!(mname.as_str(), "set" | "move"))
                        {
                            let pi = usize::from(*param_idx);
                            let mut anc_ed = Vec::new();
                            if also_elems_method {
                                self.collect_ancestor_elem_domain_writes(fields, None, &mut anc_ed);
                            }
                            if let Some(ref mut hout) = self.active_helper_scan {
                                if hout.first_mutation_site.is_none() {
                                    hout.first_mutation_site =
                                        Some((mod_id, pc_off, format!(".{mname}()")));
                                }
                                if matches!(
                                    mname.as_str(),
                                    "clear"
                                        | "truncate"
                                        | "insert"
                                        | "removeAt"
                                        | "removeWhere"
                                        | "swap"
                                        | "move"
                                        | "set"
                                        | "sortBy"
                                ) {
                                    hout.uses_draft_array_methods = true;
                                }
                                if pi < hout.param_writes.len() {
                                    hout.param_writes[pi]
                                        .insert(ModelPath::ArrayStructure(fields.clone()));
                                    if also_elems_method {
                                        hout.param_writes[pi]
                                            .insert(ModelPath::ArrayElements(fields.clone()));
                                    }
                                    for pair in anc_ed {
                                        if !hout.param_elem_domain_writes[pi].contains(&pair) {
                                            hout.param_elem_domain_writes[pi].push(pair);
                                        }
                                    }
                                }
                            }
                        } else {
                            if usize::from(*param_idx) < param_reads.len() {
                                param_reads[usize::from(*param_idx)]
                                    .insert(ModelPath::ArrayStructure(fields.clone()));
                                param_reads[usize::from(*param_idx)]
                                    .insert(ModelPath::ArrayElements(fields.clone()));
                            }
                            if is_linear
                                && is_array
                                && STANDARD_ARRAY_READ_OR_COPY_METHODS.contains(&mname.as_str())
                            {
                                let sp = self.prog.span_at_offset(mod_id, pc_off);
                                self.prog.diagnostics.push(UiDiagnostic::for_code(
                                    "PUI310",
                                    self.strict_mode,
                                    sp,
                                    format!(
                                        "Standard array method `.{mname}(...)` on a linear `Focus` array crosses the native boundary and shares elements."
                                    ),
                                    format!(
                                        "Import borrow-only `{mname}` / `find` / `some` / `reduce` / `select` / `count` from `\"perceus-ui\"`, or use `<For where={{...}} order={{...}}>`."
                                    ),
                                ));
                                return SymVal::Unknown;
                            }
                        }
                    }
                    _ => {
                        // View / Subscriptions / EventHandler (`Focus`)
                        if usize::from(*param_idx) < param_reads.len() {
                            param_reads[usize::from(*param_idx)]
                                .insert(ModelPath::ArrayStructure(fields.clone()));
                            param_reads[usize::from(*param_idx)]
                                .insert(ModelPath::ArrayElements(fields.clone()));
                        }
                        if is_array && MUTATING_ARRAY_METHODS.contains(&mname.as_str()) {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::for_code(
                                "PUI311",
                                self.strict_mode,
                                sp,
                                format!(
                                    "Mutating array method `.{mname}(...)` cannot be called on a read-only `Focus` array."
                                ),
                                "Mutate arrays only inside `tx(...)`, or sort/filter declaratively in `<For order={...} where={...}>`.",
                            ));
                        } else if is_linear
                            && is_array
                            && STANDARD_ARRAY_READ_OR_COPY_METHODS.contains(&mname.as_str())
                        {
                            let sp = self.prog.span_at_offset(mod_id, pc_off);
                            self.prog.diagnostics.push(UiDiagnostic::for_code(
                                "PUI310",
                                self.strict_mode,
                                sp,
                                format!(
                                    "Standard array method `.{mname}(...)` on a linear `Focus` array crosses the native boundary and shares elements."
                                ),
                                format!(
                                    "Import borrow-only `{mname}` / `find` / `some` / `reduce` / `select` / `count` from `\"perceus-ui\"`, or use `<For where={{...}} order={{...}}>`."
                                ),
                            ));
                            return SymVal::Unknown;
                        }
                    }
                }
            }
        }

        let _ = receiver;
        SymVal::Unknown
    }

    fn is_user_named_local(&self, mod_id: ModuleId, fn_id: FunctionId, local_slot: u16) -> bool {
        let tree = &self.prog.modules[mod_id].tree;
        let func = &tree.functions[fn_id];
        func.bindings.iter().any(|b| {
            b.storage == BindingStorage::Local(local_slot) && {
                let n = tree.names.name(b.name);
                !n.is_empty() && !n.starts_with('<') && !n.starts_with("__")
            }
        })
    }

    fn mutable_module_binding_name(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cv: u16,
    ) -> Option<String> {
        let tree = &self.prog.modules[mod_id].tree;
        let func = &tree.functions[fn_id];
        let cvar = func.closure_variables.get(usize::from(cv))?;
        let name = crate::engine::compiler::ui::module_graph::closure_name_string(func, cvar.name)?;
        if self
            .prog
            .mutable_module_bindings
            .contains(&(mod_id, name.clone()))
        {
            Some(name)
        } else {
            None
        }
    }

    fn emit_pui330_map_jsx_error(&mut self, mod_id: ModuleId, cb_fid: FunctionId, pc_off: usize) {
        let raw = &self.prog.modules[mod_id].raw_source;
        let logical = &self.prog.modules[mod_id].logical_path;
        let sp = self.prog.span_at_offset(mod_id, pc_off);

        // Extract first parameter name of the `.map((it) => <Row />)` callback if available.
        let param_name = self.prog.modules[mod_id].tree.functions[cb_fid]
            .parameters
            .first()
            .and_then(|p| *p)
            .map(|nid| self.prog.modules[mod_id].tree.names.name(nid).to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "item".to_owned());

        // Attempt mechanical rewrite `recv.map(cb)` -> `<For each={recv} key={(p) => p.id}>{cb}</For>`
        let fix = build_map_to_for_fix(logical, raw, pc_off, &param_name);

        let mut diag = UiDiagnostic::error(
            "PUI330",
            sp,
            "JSX elements returned from `.map(...)` build the interface as values; no runtime element renderer exists.",
            format!(
                "Replace with `<For each={{...}} key={{({param_name}) => {param_name}.id}}>{{({param_name}) => ...}}</For>`."
            ),
        );
        if let Some(edit) = fix {
            diag = diag.with_fix(edit);
        }
        self.prog.diagnostics.push(diag);
    }

    fn check_tx_closure_capture(
        &mut self,
        mod_id: ModuleId,
        parent_fn_id: FunctionId,
        child_fn_id: FunctionId,
        make_closure_op_idx: usize,
        pc_off: usize,
    ) {
        if !self.closure_captures_param0(mod_id, child_fn_id) {
            return;
        }
        // Check if this closure is immediately passed to `fx.request(..., cb)` or `fx.run(cb)` or `.removeWhere(cb)`!
        let ops = &self.prog.modules[mod_id].tree.functions[parent_fn_id].ops;
        let window_end = (make_closure_op_idx + 8).min(ops.len());
        for idx in (make_closure_op_idx + 1)..window_end {
            if let IrOp::Bytecode(Instruction::CallMethod(_)) = ops[idx].op {
                // Look back for `GetField2("request" | "run" | "removeWhere")`
                let is_exempt = ops[..idx].iter().rev().take(12).any(|prev| {
                    if let IrOp::Bytecode(Instruction::GetField2(kc)) = prev.op
                        && let Some(mn) = ir_const_string(
                            &self.prog.modules[mod_id].tree.functions[parent_fn_id],
                            kc,
                        )
                    {
                        matches!(mn.as_str(), "request" | "run" | "removeWhere")
                    } else {
                        false
                    }
                });
                if is_exempt {
                    return;
                }
            }
        }

        let sp = self.prog.span_at_offset(mod_id, pc_off);
        self.prog.diagnostics.push(UiDiagnostic::for_code(
            "PUI212",
            self.strict_mode,
            sp,
            "Closure inside a transaction captures the `Draft` parameter, blocking Perceus single-owner reuse.",
            "Mutate the draft directly inside the transaction body or call another top-level `tx(...)`.",
        ));
    }

    fn closure_captures_param0(&self, mod_id: ModuleId, child_fn_id: FunctionId) -> bool {
        let func = &self.prog.modules[mod_id].tree.functions[child_fn_id];
        func.closure_variables
            .iter()
            .any(|cv| cv.source == ClosureSource::ParentArgument(0))
    }

    fn closure_mutates_captured_param0_directly(
        &self,
        mod_id: ModuleId,
        child_fn_id: FunctionId,
    ) -> bool {
        let func = &self.prog.modules[mod_id].tree.functions[child_fn_id];
        let Some(cv_idx) = func
            .closure_variables
            .iter()
            .position(|cv| cv.source == ClosureSource::ParentArgument(0))
        else {
            return false;
        };
        let cv_u16 = cv_idx as u16;
        // True if `GetVarRef(cv_u16)` is followed by `PutField` / `PutArrayEl` (direct draft mutation after tx ended)
        for (i, sop) in func.ops.iter().enumerate() {
            if matches!(
                sop.op,
                IrOp::Bytecode(Instruction::GetVarRef(c) | Instruction::GetVarRefCheck(c)) if c == cv_u16
            ) && func.ops[i + 1..].iter().take(6).any(|n| {
                matches!(
                    n.op,
                    IrOp::Bytecode(Instruction::PutField(_) | Instruction::PutArrayEl)
                )
            }) {
                return true;
            }
        }
        false
    }

    fn validate_local_transient_init(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        call_op_idx: usize,
        _pc_off: usize,
        local_fields: &mut Vec<(String, LocalFieldKind)>,
    ) {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        // Find the `Instruction::Object` immediately preceding `call_op_idx`
        let Some(obj_pos) = (0..call_op_idx)
            .rev()
            .find(|&i| matches!(func.ops[i].op, IrOp::Bytecode(Instruction::Object)))
        else {
            return;
        };
        let mut depth: isize = 1;
        let mut prop_start = obj_pos + 1;
        for idx in (obj_pos + 1)..call_op_idx {
            if depth == 2
                && let IrOp::Bytecode(Instruction::DefineField(key_c)) = func.ops[idx].op
            {
                let fname = ir_const_string(func, key_c).unwrap_or_default();
                let slice = &func.ops[prop_start..idx];
                let mut is_bad_non_scalar = false;
                let mut kind = LocalFieldKind::Number;
                for sop in slice {
                    match &sop.op {
                        IrOp::Bytecode(
                            Instruction::Object
                            | Instruction::ArrayFrom(_)
                            | Instruction::Construct(_),
                        )
                        | IrOp::MakeClosure(_) => {
                            is_bad_non_scalar = true;
                        }
                        IrOp::Bytecode(Instruction::PushTrue | Instruction::PushFalse) => {
                            kind = LocalFieldKind::Boolean;
                        }
                        IrOp::PushConstant(c) => {
                            if ir_const_string(func, *c).is_some() {
                                kind = LocalFieldKind::String;
                            }
                        }
                        _ => {}
                    }
                }
                if is_bad_non_scalar {
                    // `PUI320` withdrawn (`D7`): non-scalar `local(...)` fields live in value slots (`__pui_VALS`).
                    kind = LocalFieldKind::AnyVal;
                }
                if !local_fields.iter().any(|(n, _)| n == &fname) {
                    local_fields.push((fname, kind));
                }
                depth = 1;
                prop_start = idx + 1;
                continue;
            }
            let (popped, pushed) = func.ops[idx].op.stack_effect();
            depth = (depth - popped as isize) + pushed as isize;
        }
    }

    fn call_site_has_key_option(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        call_op_idx: usize,
    ) -> bool {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let start = call_op_idx.saturating_sub(16);
        func.ops[start..call_op_idx].iter().any(|sop| {
            if let IrOp::Bytecode(Instruction::DefineField(kc)) = sop.op {
                ir_const_string(func, kc).as_deref() == Some("key")
            } else {
                false
            }
        })
    }

    #[allow(clippy::too_many_lines)]
    fn scan_jsx_subtree(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        caller_name: &str,
        role: ScanRole,
        domain_id: DomainId,
        param0_ty: Option<&ModelType>,
        helpers: &[HelperSummary],
        node_id: usize,
        arg_syms: &[SymVal],
        local_syms: &[SymVal],
        param_reads: &mut [BTreeSet<ModelPath>],
        buffer_reads: &mut BTreeSet<u16>,
        impure_site: &mut Option<(ModuleId, usize, String)>,
        child_components: &mut BTreeSet<usize>,
    ) {
        let node: FrontEndJsxNode = self.prog.modules[mod_id].tree.jsx_views[node_id].clone();

        // 1. Resolve tag (`<Sprite>`, `<Surface>` capabilities `PUI620`, or child component `child_components`)
        if let Some(tag_eid) = node.tag_mark_expr_id {
            let tag_sym = self.resolve_jsx_tag_symbol(mod_id, fn_id, tag_eid);
            match tag_sym {
                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::ElemSprite)) => {
                    self.record_capability(mod_id, node.span, "ui.sprite");
                }
                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::ElemSurface)) => {
                    self.record_capability(mod_id, node.span, "ui.surface");
                }
                Some(ResolvedSymbol::Component(cid)) => {
                    child_components.insert(cid);
                }
                _ => {}
            }
        }

        // 2. Scan attributes
        for attr in &node.attributes {
            match attr {
                FrontEndJsxAttr::Spread { span, .. } => {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI312",
                        self.strict_mode,
                        sp,
                        "JSX attribute spread `{...props}` prevents static slot allocation in the incremental view compiler.",
                        "Pass explicit named props (`class={...} onPress={...}`) instead of `{...props}`.",
                    ));
                }
                FrontEndJsxAttr::Named { name, value, .. } => match value {
                    FrontEndJsxAttrValue::BoolShorthand | FrontEndJsxAttrValue::String { .. } => {}
                    FrontEndJsxAttrValue::Jsx(cid) => {
                        self.scan_jsx_subtree(
                            mod_id,
                            fn_id,
                            caller_name,
                            role,
                            domain_id,
                            param0_ty,
                            helpers,
                            *cid,
                            arg_syms,
                            local_syms,
                            param_reads,
                            buffer_reads,
                            impure_site,
                            child_components,
                        );
                    }
                    FrontEndJsxAttrValue::Expr {
                        mark_expr_id: Some(eid),
                        ..
                    } => {
                        let is_event = is_on_handler_name(name);
                        self.scan_jsx_expr_slice(
                            mod_id,
                            fn_id,
                            caller_name,
                            role,
                            domain_id,
                            param0_ty,
                            helpers,
                            *eid,
                            is_event,
                            arg_syms,
                            local_syms,
                            param_reads,
                            buffer_reads,
                            impure_site,
                            child_components,
                        );
                    }
                    FrontEndJsxAttrValue::Expr { .. } => {}
                },
            }
        }

        // 3. Scan children
        for ch in &node.children {
            match ch {
                FrontEndJsxChild::Text { .. } => {}
                FrontEndJsxChild::Element(cid) => {
                    self.scan_jsx_subtree(
                        mod_id,
                        fn_id,
                        caller_name,
                        role,
                        domain_id,
                        param0_ty,
                        helpers,
                        *cid,
                        arg_syms,
                        local_syms,
                        param_reads,
                        buffer_reads,
                        impure_site,
                        child_components,
                    );
                }
                FrontEndJsxChild::Expr {
                    mark_expr_id: Some(eid),
                    ..
                } => {
                    self.scan_jsx_expr_slice(
                        mod_id,
                        fn_id,
                        caller_name,
                        role,
                        domain_id,
                        param0_ty,
                        helpers,
                        *eid,
                        false,
                        arg_syms,
                        local_syms,
                        param_reads,
                        buffer_reads,
                        impure_site,
                        child_components,
                    );
                }
                FrontEndJsxChild::Expr { .. } => {}
            }
        }
    }

    fn resolve_jsx_tag_symbol(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        tag_eid: u32,
    ) -> Option<ResolvedSymbol> {
        let tree = &self.prog.modules[mod_id].tree;
        let range = tree
            .ui_meta
            .locate_jsx_expr_ops(&tree.functions[fn_id].ops, tag_eid)?;
        let mut sym = None;
        for sop in &tree.functions[fn_id].ops[range] {
            match sop.op {
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv))
                    if sym.is_none() =>
                {
                    sym = self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv);
                }
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    if let Some(ResolvedSymbol::Namespace(ns_mod)) = sym {
                        let fname = ir_const_string(&tree.functions[fn_id], kc)?;
                        sym = self
                            .prog
                            .modules
                            .get(ns_mod)?
                            .value_exports
                            .get(&fname)
                            .copied();
                    }
                }
                _ => {}
            }
        }
        sym
    }

    fn scan_jsx_expr_slice(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        caller_name: &str,
        role: ScanRole,
        domain_id: DomainId,
        param0_ty: Option<&ModelType>,
        helpers: &[HelperSummary],
        expr_id: u32,
        is_event_attr: bool,
        arg_syms: &[SymVal],
        local_syms: &[SymVal],
        param_reads: &mut [BTreeSet<ModelPath>],
        buffer_reads: &mut BTreeSet<u16>,
        impure_site: &mut Option<(ModuleId, usize, String)>,
        child_components: &mut BTreeSet<usize>,
    ) {
        let Some(range): Option<Range<usize>> =
            self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                &self.prog.modules[mod_id].tree.functions[fn_id].ops,
                expr_id,
            )
        else {
            return;
        };

        // If `is_event_attr` and the expression is a single closure `onPress={() => ...}`,
        // scan that closure as `ScanRole::EventHandler` (checking `PUI401`, allowing `tx` dispatches)!
        if is_event_attr {
            let single_closure = {
                let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                let mut found = None;
                let mut other = false;
                for sop in &func.ops[range.clone()] {
                    match sop.op {
                        IrOp::UiMark(_) => {}
                        IrOp::MakeClosure(c) if found.is_none() => {
                            if let Some(IrConstant::Child(cfid)) = func.constants.get(c as usize) {
                                found = Some(*cfid);
                            }
                        }
                        _ => other = true,
                    }
                }
                if other { None } else { found }
            };
            if let Some(handler_fid) = single_closure {
                let comp_id = match role {
                    ScanRole::View { comp_id } | ScanRole::EventHandler { comp_id } => comp_id,
                    _ => 0,
                };
                // `PUI401` withdrawn (`D3`): event handler bodies may be any JavaScript, including `async`.
                let _ = self.prog.modules[mod_id].tree.functions[handler_fid].execution_kind;
                let mut h_reads = vec![BTreeSet::new(); 1];
                let mut h_bufs = BTreeSet::new();
                let mut h_impure = None;
                let mut h_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
                let mut h_c = BTreeSet::new();
                let mut h_l = Vec::new();
                let mut h_v = 0usize;
                let h_env =
                    self.derive_child_closure_syms(mod_id, handler_fid, arg_syms, local_syms);
                self.closure_env_stack.push(h_env);
                self.scan_function_ir(
                    mod_id,
                    handler_fid,
                    caller_name,
                    ScanRole::EventHandler { comp_id },
                    domain_id,
                    None,
                    helpers,
                    &mut h_reads,
                    &mut h_bufs,
                    &mut h_impure,
                    &mut h_w,
                    &mut h_c,
                    &mut h_l,
                    &mut h_v,
                );
                self.closure_env_stack.pop();
                if let Some(r0) = param_reads.first_mut()
                    && let Some(hr0) = h_reads.into_iter().next()
                {
                    r0.extend(hr0);
                }
                buffer_reads.extend(h_bufs);
                child_components.extend(h_c);
                return;
            }
        }

        // Otherwise evaluate the JSX `{expr}` slice symbolically in the enclosing component's scope!
        let handler_prop_names = self.collect_component_handler_prop_names(mod_id, fn_id);
        let mut stack: Vec<SymVal> = Vec::new();
        let mut dummy_allocs = BTreeMap::new();
        let mut next_aid = 10_000usize;
        let mut dummy_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
        let mut dummy_l = Vec::new();
        let mut dummy_composed = Vec::new();

        let mut nested_expr_depth = 0usize;
        for idx in range {
            let (op_clone, pc_off) = {
                let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                let sop = &func.ops[idx];
                (
                    crate::engine::compiler::ui::emitter::clone_spanned_ir_op(sop).op,
                    sop.pc_site
                        .map_or(func.source.span.start.byte_offset, |s| s.as_usize()),
                )
            };
            if let IrOp::UiMark(mid) = op_clone {
                match self.prog.modules[mod_id]
                    .tree
                    .ui_meta
                    .marks
                    .get(mid as usize)
                {
                    Some(crate::engine::compiler::ui::front_end::UiMarkKind::JsxExprStart(
                        inner_eid,
                    )) if *inner_eid != expr_id => {
                        nested_expr_depth += 1;
                        continue;
                    }
                    Some(crate::engine::compiler::ui::front_end::UiMarkKind::JsxExprEnd(
                        inner_eid,
                    )) if *inner_eid != expr_id => {
                        nested_expr_depth = nested_expr_depth.saturating_sub(1);
                        continue;
                    }
                    _ => {}
                }
            }
            if nested_expr_depth > 0 {
                continue;
            }
            match op_clone {
                IrOp::UiJsx(nested_jid) => {
                    self.scan_jsx_subtree(
                        mod_id,
                        fn_id,
                        caller_name,
                        role,
                        domain_id,
                        param0_ty,
                        helpers,
                        nested_jid as usize,
                        arg_syms,
                        local_syms,
                        param_reads,
                        buffer_reads,
                        impure_site,
                        child_components,
                    );
                    stack.push(SymVal::JsxElement(nested_jid as usize));
                }
                IrOp::MakeClosure(c_idx) => {
                    let cfid = match self.prog.modules[mod_id].tree.functions[fn_id]
                        .constants
                        .get(c_idx as usize)
                    {
                        Some(IrConstant::Child(fid)) => Some(*fid),
                        _ => None,
                    };
                    if let Some(child_fn) = cfid {
                        // Render prop `(item) => <Row item={item} />` inside `<For>` / `<Show>` / `<Stack>`!
                        let child_role = if is_event_attr {
                            let cid = match role {
                                ScanRole::View { comp_id } => comp_id,
                                _ => 0,
                            };
                            ScanRole::EventHandler { comp_id: cid }
                        } else {
                            role
                        };
                        let mut c_reads = vec![BTreeSet::new(); 1];
                        let mut c_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
                        let mut c_l = Vec::new();
                        let mut c_v = 0usize;
                        let c_env =
                            self.derive_child_closure_syms(mod_id, child_fn, arg_syms, local_syms);
                        self.closure_env_stack.push(c_env);
                        self.scan_function_ir(
                            mod_id,
                            child_fn,
                            caller_name,
                            child_role,
                            domain_id,
                            None,
                            helpers,
                            &mut c_reads,
                            buffer_reads,
                            impure_site,
                            &mut c_w,
                            child_components,
                            &mut c_l,
                            &mut c_v,
                        );
                        self.closure_env_stack.pop();
                        if let Some(r0) = param_reads.first_mut()
                            && let Some(cr0) = c_reads.into_iter().next()
                        {
                            r0.extend(cr0);
                        }
                    }
                    let closure_sym = cfid.map_or(SymVal::Unknown, |child_fn| {
                        let c_env =
                            self.derive_child_closure_syms(mod_id, child_fn, arg_syms, local_syms);
                        SymVal::Closure(child_fn, c_env)
                    });
                    stack.push(closure_sym);
                }
                IrOp::PushConstant(_) => stack.push(SymVal::Scalar),
                IrOp::Bytecode(insn) => match insn {
                    Instruction::GetArg(a) => stack.push(
                        arg_syms
                            .get(usize::from(a))
                            .cloned()
                            .unwrap_or(SymVal::Unknown),
                    ),
                    Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => stack.push(
                        local_syms
                            .get(usize::from(l))
                            .cloned()
                            .unwrap_or(SymVal::Unknown),
                    ),
                    Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv) => {
                        // `PUI301` note (`D20`): check if a view reads a module-level mutable (`let`/`var`) binding.
                        if matches!(role, ScanRole::View { .. } | ScanRole::Helper)
                            && impure_site.is_none()
                            && let Some(bname) = self.mutable_module_binding_name(mod_id, fn_id, cv)
                        {
                            *impure_site = Some((
                                mod_id,
                                pc_off,
                                format!("module-level mutable variable `{bname}`"),
                            ));
                        }
                        if let Some(captured) = self
                            .closure_env_stack
                            .last()
                            .and_then(|m| m.get(&cv))
                            .cloned()
                        {
                            stack.push(captured);
                        } else if let Some(sym) =
                            self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
                        {
                            if let ResolvedSymbol::Buffer(bidx) = sym {
                                let bid = self.prog.buffers[bidx].buffer_id;
                                buffer_reads.insert(bid);
                                stack.push(SymVal::Workspace(bid));
                            } else {
                                stack.push(SymVal::Symbol(sym));
                            }
                        } else {
                            stack.push(SymVal::Unknown);
                        }
                    }
                    Instruction::GetVar(cv) | Instruction::GetVarUndef(cv) => {
                        if let Some(g) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                            stack.push(SymVal::Global(g));
                        } else {
                            stack.push(SymVal::Unknown);
                        }
                    }
                    Instruction::GetField(kc) => {
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        let fname =
                            ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                                .unwrap_or_default();
                        let next =
                            self.step_get_field(base, &fname, &handler_prop_names, param_reads);
                        stack.push(next);
                    }
                    Instruction::GetField2(kc) => {
                        let base = stack.last().cloned().unwrap_or(SymVal::Unknown);
                        let fname =
                            ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                                .unwrap_or_default();
                        let m = match &base {
                            SymVal::Global(g) => SymVal::GlobalMethod {
                                global: g.clone(),
                                method: fname,
                            },
                            SymVal::ModelSlice { fields, .. }
                                if fields.is_empty() && handler_prop_names.contains(&fname) =>
                            {
                                SymVal::HandlerProp(fname)
                            }
                            SymVal::ModelSlice { .. } => SymVal::SliceMethod {
                                slice: Box::new(base),
                                method: fname,
                            },
                            _ => {
                                if matches!(fname.as_str(), "map" | "push") {
                                    SymVal::NamedMethod(fname)
                                } else {
                                    self.step_get_field(
                                        base,
                                        &fname,
                                        &handler_prop_names,
                                        param_reads,
                                    )
                                }
                            }
                        };
                        stack.push(m);
                    }
                    Instruction::GetArrayEl => {
                        let _i = stack.pop();
                        let base = stack.pop().unwrap_or(SymVal::Unknown);
                        if let SymVal::ModelSlice {
                            param_idx,
                            domain_id: dom,
                            fields,
                            ty,
                            ..
                        } = base
                        {
                            if usize::from(param_idx) < param_reads.len() {
                                param_reads[usize::from(param_idx)]
                                    .insert(ModelPath::ArrayElements(fields.clone()));
                            }
                            let et = match ty {
                                Some(ModelType::Array(inner)) => Some(*inner),
                                _ => None,
                            };
                            stack.push(SymVal::ModelSlice {
                                param_idx,
                                domain_id: dom,
                                fields,
                                ty: et,
                                is_array_elem: true,
                            });
                        } else if let SymVal::Workspace(bid) = base {
                            buffer_reads.insert(bid);
                            stack.push(SymVal::Scalar);
                        } else {
                            stack.push(SymVal::Unknown);
                        }
                    }
                    Instruction::Call(argc_u16) => {
                        let argc = usize::from(argc_u16);
                        let mut args = Vec::with_capacity(argc);
                        for _ in 0..argc {
                            args.push(stack.pop().unwrap_or(SymVal::Unknown));
                        }
                        args.reverse();
                        let callee = stack.pop().unwrap_or(SymVal::Unknown);
                        let r = self.handle_direct_call(
                            mod_id,
                            fn_id,
                            caller_name,
                            idx,
                            pc_off,
                            role,
                            callee,
                            &args,
                            arg_syms,
                            local_syms,
                            helpers,
                            param_reads,
                            buffer_reads,
                            impure_site,
                            None,
                            &mut dummy_l,
                            &mut next_aid,
                            &mut dummy_composed,
                        );
                        stack.push(r);
                    }
                    Instruction::CallMethod(argc_u16) => {
                        let argc = usize::from(argc_u16);
                        let mut args = Vec::with_capacity(argc);
                        for _ in 0..argc {
                            args.push(stack.pop().unwrap_or(SymVal::Unknown));
                        }
                        args.reverse();
                        let method = stack.pop().unwrap_or(SymVal::Unknown);
                        let recv = stack.pop().unwrap_or(SymVal::Unknown);
                        let r = self.handle_method_call(
                            mod_id,
                            fn_id,
                            caller_name,
                            idx,
                            pc_off,
                            role,
                            recv,
                            method,
                            &args,
                            false,
                            false,
                            param_reads,
                            impure_site,
                            &mut dummy_w,
                            &mut dummy_allocs,
                        );
                        stack.push(r);
                    }
                    other => {
                        let (popped, pushed) = other.stack_effect();
                        for _ in 0..popped {
                            let _ = stack.pop();
                        }
                        for _ in 0..pushed {
                            stack.push(SymVal::Scalar);
                        }
                    }
                },
                other_op => {
                    let (popped, pushed) = other_op.stack_effect();
                    for _ in 0..popped {
                        let _ = stack.pop();
                    }
                    for _ in 0..pushed {
                        stack.push(SymVal::Unknown);
                    }
                }
            }
        }

        // If an event attribute resolved to a preamble closure reference (`onPress={settle}`),
        // scan that closure as `ScanRole::EventHandler` so its reads and checks are included!
        if is_event_attr && let Some(SymVal::Closure(handler_fid, c_env)) = stack.last().cloned() {
            let comp_id = match role {
                ScanRole::View { comp_id } | ScanRole::EventHandler { comp_id } => comp_id,
                _ => 0,
            };
            let mut h_reads = vec![BTreeSet::new(); 1];
            let mut h_bufs = BTreeSet::new();
            let mut h_impure = None;
            let mut h_w = (BTreeSet::new(), BTreeSet::new(), Vec::new());
            let mut h_c = BTreeSet::new();
            let mut h_l = Vec::new();
            let mut h_v = 0usize;
            self.closure_env_stack.push(c_env);
            self.scan_function_ir(
                mod_id,
                handler_fid,
                caller_name,
                ScanRole::EventHandler { comp_id },
                domain_id,
                None,
                helpers,
                &mut h_reads,
                &mut h_bufs,
                &mut h_impure,
                &mut h_w,
                &mut h_c,
                &mut h_l,
                &mut h_v,
            );
            self.closure_env_stack.pop();
            if let Some(r0) = param_reads.first_mut()
                && let Some(hr0) = h_reads.into_iter().next()
            {
                r0.extend(hr0);
            }
            buffer_reads.extend(h_bufs);
            child_components.extend(h_c);
        }
    }
}

fn prefix_model_path(prefix: &[String], rel: &ModelPath) -> ModelPath {
    if prefix.is_empty() {
        return rel.clone();
    }
    let mut joined = prefix.to_vec();
    match rel {
        ModelPath::Field(p) => {
            joined.extend(p.iter().cloned());
            ModelPath::Field(joined)
        }
        ModelPath::ArrayStructure(p) => {
            joined.extend(p.iter().cloned());
            ModelPath::ArrayStructure(joined)
        }
        ModelPath::ArrayElements(p) => {
            joined.extend(p.iter().cloned());
            ModelPath::ArrayElements(joined)
        }
        ModelPath::Buffer(b) => ModelPath::Buffer(*b),
    }
}

#[must_use]
pub fn is_on_handler_name(name: &str) -> bool {
    name.len() >= 3 && name.starts_with("on") && name.as_bytes()[2].is_ascii_uppercase()
}

fn find_root_chains_for_model_type(
    layout: &ModelLayout,
    target: &ModelType,
) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    fn walk(
        layout: &ModelLayout,
        cur: &ModelType,
        target: &ModelType,
        prefix: Vec<String>,
        under_array: Option<Vec<String>>,
        visited: &mut BTreeSet<usize>,
        fields_out: &mut Vec<Vec<String>>,
        arrays_out: &mut Vec<Vec<String>>,
    ) {
        if cur == target {
            if let Some(arr_p) = under_array {
                if !arrays_out.contains(&arr_p) {
                    arrays_out.push(arr_p);
                }
            } else if !fields_out.contains(&prefix) {
                fields_out.push(prefix);
            }
            return;
        }
        match cur {
            ModelType::Struct(sid) => {
                if visited.insert(*sid) {
                    if let Some(st) = layout.structs.get(*sid) {
                        for f in &st.fields {
                            let mut next_p = prefix.clone();
                            next_p.push(f.name.clone());
                            walk(
                                layout,
                                &f.ty,
                                target,
                                next_p,
                                under_array.clone(),
                                visited,
                                fields_out,
                                arrays_out,
                            );
                        }
                    }
                    visited.remove(sid);
                }
            }
            ModelType::Array(elem) => {
                let next_arr = Some(under_array.unwrap_or_else(|| prefix.clone()));
                walk(
                    layout, elem, target, prefix, next_arr, visited, fields_out, arrays_out,
                );
            }
            ModelType::Nullable(inner) => {
                walk(
                    layout,
                    inner,
                    target,
                    prefix,
                    under_array,
                    visited,
                    fields_out,
                    arrays_out,
                );
            }
            ModelType::DiscriminatedUnion { variants, .. } => {
                for (_, vsid) in variants {
                    let vty = ModelType::Struct(*vsid);
                    walk(
                        layout,
                        &vty,
                        target,
                        prefix.clone(),
                        under_array.clone(),
                        visited,
                        fields_out,
                        arrays_out,
                    );
                }
            }
            _ => {}
        }
    }

    let mut fields_out = Vec::new();
    let mut arrays_out = Vec::new();
    if let Some(ref root_ty) = layout.root_type {
        let mut visited = BTreeSet::new();
        walk(
            layout,
            root_ty,
            target,
            Vec::new(),
            None,
            &mut visited,
            &mut fields_out,
            &mut arrays_out,
        );
    }
    (fields_out, arrays_out)
}

/// Mechanical rewrite for `PUI330`: rewrites `expr.map((it) => <Row />)` (and surrounding
/// `{...}` if inside a JSX expression child) into
/// `<For each={expr} key={(it) => it.id}>{(it) => <Row />}</For>`.
fn build_map_to_for_fix(
    file: &str,
    source: &str,
    pc_off: usize,
    param_name: &str,
) -> Option<crate::engine::compiler::ui::diag::UiFixEdit> {
    let bytes = source.as_bytes();
    let clamped = pc_off.min(bytes.len());
    // Locate `.map(` near `pc_off` (either right before or right after `pc_off`)
    let search_start = clamped.saturating_sub(64);
    let search_end = (clamped + 64).min(bytes.len());
    let window = source.get(search_start..search_end)?;
    let rel_map = window.find(".map(")?;
    let dot_pos = search_start + rel_map;
    let open_paren = dot_pos + 4; // index of '('

    // Scan backward from `dot_pos` to capture receiver expression (identifiers, `.`, `[...]`, `(...)`)
    let mut recv_start = dot_pos;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while recv_start > 0 {
        let b = bytes[recv_start - 1];
        match b {
            b')' => {
                paren_depth += 1;
                recv_start -= 1;
            }
            b'(' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
                recv_start -= 1;
            }
            b']' => {
                bracket_depth += 1;
                recv_start -= 1;
            }
            b'[' => {
                if bracket_depth == 0 {
                    break;
                }
                bracket_depth -= 1;
                recv_start -= 1;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'.' => {
                recv_start -= 1;
            }
            _ if paren_depth > 0 || bracket_depth > 0 => {
                recv_start -= 1;
            }
            _ => break,
        }
    }
    let recv = source.get(recv_start..dot_pos)?.trim();
    if recv.is_empty() {
        return None;
    }

    // Scan forward from `open_paren` to find matching `)`
    let mut depth = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut esc = false;
    let mut close_paren = None;
    for (i, &b) in bytes.iter().enumerate().skip(open_paren) {
        if let Some(q) = in_quote {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                in_quote = None;
            }
            continue;
        }
        match b {
            b'\'' | b'"' | b'`' => in_quote = Some(b),
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_paren = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let close_paren = close_paren?;
    let callback_src = source.get((open_paren + 1)..close_paren)?.trim();
    if callback_src.is_empty() {
        return None;
    }

    // If surrounded by JSX child braces `{ recv.map(...) }`, replace the braces too!
    let mut replace_start = recv_start;
    let mut replace_end = close_paren + 1;
    let before = source[..recv_start].trim_end();
    let after = source[replace_end..].trim_start();
    if before.ends_with('{') && after.starts_with('}') {
        replace_start = before.len() - 1;
        replace_end = source.len() - after.len() + 1;
    }

    let replacement = format!(
        "<For each={{{recv}}} key={{({param_name}) => {param_name}.id}}>{{{callback_src}}}</For>"
    );
    Some(crate::engine::compiler::ui::diag::UiFixEdit {
        description: "Rewrite `.map(...)` returning JSX to `<For>`".to_owned(),
        span: crate::engine::compiler::ui::diag::UiSpan::from_bytes(
            file,
            source,
            replace_start,
            replace_end,
        ),
        replacement,
    })
}

#[must_use]
pub(crate) fn is_pure_total_method_name(name: &str) -> bool {
    matches!(
        name,
        // Math.* (excluding `random`)
        "abs"
            | "acos"
            | "acosh"
            | "asin"
            | "asinh"
            | "atan"
            | "atan2"
            | "atanh"
            | "cbrt"
            | "ceil"
            | "clz32"
            | "cos"
            | "cosh"
            | "exp"
            | "expm1"
            | "floor"
            | "fround"
            | "hypot"
            | "imul"
            | "log"
            | "log10"
            | "log1p"
            | "log2"
            | "max"
            | "min"
            | "pow"
            | "round"
            | "sign"
            | "sin"
            | "sinh"
            | "sqrt"
            | "tan"
            | "tanh"
            | "trunc"
            // Number.*
            | "isFinite"
            | "isInteger"
            | "isNaN"
            | "isSafeInteger"
            // String.prototype.* & scalar Array.prototype.{includes, indexOf, lastIndexOf}
            | "slice"
            | "substring"
            | "trim"
            | "trimStart"
            | "trimEnd"
            | "toLowerCase"
            | "toUpperCase"
            | "includes"
            | "startsWith"
            | "endsWith"
            | "indexOf"
            | "lastIndexOf"
            | "charAt"
            | "charCodeAt"
    )
}
