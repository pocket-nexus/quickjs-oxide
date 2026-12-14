//! Builder-free Perceus-UI View Planner (`docs/perceus-ui/implementation.md#212`).
//!
//! Phase 1 of the split view pipeline: walks the linked TSX/JSX IR with **zero**
//! `StackFnBuilder` handles, **zero** `ModuleIrLinker` handles, and **zero** mutations to
//! `LinkedProgram`. Produces a complete [`ViewPlan`] (with exact [`UnitSlotCounts`],
//! `PlannedNode`s, `PlannedBinding`s, `PlannedHandler`s, `PlannedRegion`s, `PlannedChildUnit`s,
//! `PlannedRegistration`s, subtree dirty masks, and derived LIFO unmount cleanups) plus
//! per-unit [`PlannedUnitBody`] op lists consumed by `view.rs`'s `ViewEmitter` **only after**
//! `verify_view_plan` passes.
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::rc::Rc;

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::{ClosureSource, TsTypeHint};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::bindings::BindingStorage;
use crate::engine::compiler::model::ir::{FunctionId, IrConstant, IrOp};
use crate::engine::compiler::ui::dirty::{DirtyAllocation, DirtyMask};
use crate::engine::compiler::ui::front_end::UiMarkKind;
use crate::engine::compiler::ui::jsx::{
    FrontEndJsxAttr, FrontEndJsxAttrValue, FrontEndJsxChild, FrontEndJsxNode,
};
use crate::engine::compiler::ui::model::{FlatArgShape, FlatScalarKind, ModelLayout, ModelType};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ResolvedSymbol, ir_const_string,
};
use crate::engine::compiler::ui::plan::{
    PlannedAnchor, PlannedBinding, PlannedBindingKind, PlannedChildUnit, PlannedHandler,
    PlannedNode, PlannedParent, PlannedRegion, PlannedRegionKind, PlannedRegistration, PlannedRoot,
    UnitSlotCounts, ViewPlan, ViewUnitPlan,
};
use crate::engine::compiler::ui::reference::{
    CompiledClassAttr, CondClassInput, ProgramStyles, find_n_values_end_until, insn_stack_effect,
    split_balanced_arg_slices,
};
use crate::engine::compiler::ui::style::STYLE_ID_NONE;
use crate::engine::compiler::ui::summary::{
    HelperScalarKind, ModelPath, ProgramSummaries, is_pure_total_method_name,
};
use crate::engine::compiler::ui::tx::CompiledTransactions;
use crate::engine::compiler::ui::view::{
    EVT_INPUT, EVT_SUBMIT, EVT_SWIPE, HostEncoding, event_attr_mask, host_style_prop_id,
};
use crate::engine::value::PrimitiveValue;

// ============================================================================
// Pure View Planning / Environment Data Types (Zero Builder Handles)
// ============================================================================

#[derive(Clone, Debug)]
pub(crate) enum LocalFieldSlot {
    Num { off: usize, is_bool: bool },
    Str { off: usize },
    Val { off: usize },
}

#[derive(Clone, Debug)]
pub(crate) enum BoundValue {
    /// Root `Model` (`Arg(0)` of every view unit) followed by static field/index hops!
    ModelPath {
        steps: Vec<ModelAccessStep>,
        ty: Option<ModelType>,
        key_field: Option<(String, bool)>,
    },
    /// Extra positional parameter `Arg(arg_idx)` on the current `ViewUnit` (`origIdx`, `posIdx`, etc.).
    UnitArg {
        arg_idx: u16,
        is_string: bool,
    },
    /// Element `Arg(src_arg)[Arg(idx_arg)]` of a shared/derived `<For each={...}>` row unit (and any
    /// nested `<Show>` / `<Switch>` child units that inherit `(src_arg, idx_arg)` as context args)!
    SharedArrayElem {
        src_arg: u16,
        idx_arg: u16,
    },
    /// Emitter-only local slot inside the active `StackFnBuilder` (used during `<For>` / inline
    /// array combinator loop lowering; never constructed by `ViewPlanner`).
    BuilderLocal {
        mount_loc: u16,
        patch_loc: u16,
        is_string: bool,
    },
    /// Enclosing `<FocusScope>` scope-id local identified purely by `(owner_unit_id, scope_slot)`
    /// (resolved to its `mount` temporary local inside `ViewEmitter`).
    FocusScopeLocal {
        owner_unit_id: usize,
        scope_slot: usize,
    },
    /// Component preamble local (`const x = ...`): identified purely by `(owner_unit_id, scope_id, ir_loc)`
    /// and pre-allocated per-instance `val_off` in `__pui_VALS` (`D18`). `ViewEmitter` maps
    /// `(owner_unit_id, scope_id, ir_loc)` to `(mount_loc, patch_loc, relay_bundle_loc)`.
    PreambleLocal {
        owner_unit_id: usize,
        scope_id: usize,
        ir_loc: u16,
        val_off: usize,
        scalar_kind: Option<FlatScalarKind>,
        deps_d0: BTreeSet<ModelPath>,
    },
    /// Cached derived value in `__pui_VALS[vBase + val_off]`.
    ValSlot {
        val_off: usize,
    },
    /// Symbolic result of `const x = find(linearArr, predArrow)`: stores ONLY the matching integer
    /// index (`-1` if not found, `0..N-1` if found) keyed by `(owner_unit_id, find_id)`.
    FoundLinearElem {
        mod_id: ModuleId,
        fn_id: FunctionId,
        arr_range: Range<usize>,
        env: Rc<ViewEnv>,
        owner_unit_id: usize,
        find_id: usize,
        deps_d0: BTreeSet<ModelPath>,
    },
    /// Component-local `local({ ... })` transient record fields on `owner_unit_id`'s `instId`.
    LocalRecord {
        owner_unit_id: usize,
        fields: BTreeMap<String, LocalFieldSlot>,
    },
    /// Inline expression slice from a caller module/function (e.g. `props.label` specialized at call site).
    CallerExpr {
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: Rc<ViewEnv>,
    },
    /// Indexed element `arr_expr[Arg(idx_arg)]` (for `<Index each={nonModelArr}>` without mutating `prog`).
    IndexedCallerExpr {
        mod_id: ModuleId,
        fn_id: FunctionId,
        arr_range: Range<usize>,
        idx_arg: u16,
        env: Rc<ViewEnv>,
    },
    /// Constant literal value (e.g. `props.variant = "primary"`, `props.keepAlive = 2`, omitted `undefined`).
    ConstNum(f64),
    ConstBool(bool),
    ConstStr(String),
    ConstUndefined,
    /// Specialized JSX children or render-prop arrow passed via `children` / `fallback` / `header`.
    SlotTemplate(SlotPayload),
    /// Callback arrow passed via `onPress={...}` / `onSelect={...}` / `onChange={...}`!
    CallbackArrow {
        mod_id: ModuleId,
        arrow_fn_id: FunctionId,
        env: Rc<ViewEnv>,
    },
    /// Props object mapping `prop_name -> BoundValue` when specializing a child component!
    PropsObject(BTreeMap<String, BoundValue>),
    /// Local slot `(frame_depth, slot)` on a hoisted event handler builder frame.
    HandlerLocal {
        frame_depth: u16,
        slot: u16,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum ModelAccessStep {
    Field(String),
    /// Dynamic index stored in `UnitArg(arg_idx)` with optional `<For>` key metadata `(key_field, is_string_key)`!
    ArrayIndexArg {
        arg_idx: u16,
        key_field: Option<(String, bool)>,
    },
    /// Last element `arr[arr.length - 1]` (e.g. `top(m.nav)` / `nav.entries[len - 1]`).
    ArrayLast,
}

#[derive(Clone, Debug)]
pub(crate) enum SlotPayload {
    JsxChildren {
        mod_id: ModuleId,
        owner_fn: FunctionId,
        children: Vec<FrontEndJsxChild>,
        env: Rc<ViewEnv>,
    },
    JsxNode {
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_id: usize,
        env: Rc<ViewEnv>,
    },
    RenderArrow {
        mod_id: ModuleId,
        arrow_fn_id: FunctionId,
        env: Rc<ViewEnv>,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ViewEnv {
    /// Unique invocation scope ID assigned by `ViewPlanner` for each function/component specialization
    /// so inlined child components never collide on `(unit_id, ir_loc)` preamble slots.
    pub scope_id: usize,
    /// Map `FunctionIr` parameter index `0..N` -> `BoundValue`.
    pub args: BTreeMap<u16, BoundValue>,
    /// Map `FunctionIr` local slot `0..N` -> `BoundValue`.
    pub locals: BTreeMap<u16, BoundValue>,
    /// Map `FunctionIr` closure variable index `0..N` -> `BoundValue` (for inline render arrows capturing outer locals/params!).
    pub closures: BTreeMap<u16, BoundValue>,
    /// Enclosing focus scope metadata (`scopeId`, `gridCols`).
    pub focus_scope_arg: Option<BoundValue>,
    pub focus_grid_cols: i32,
    /// True when lowering inside a nested JS closure (`IrOp::MakeClosure`) within an event handler.
    pub in_handler_closure: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ParentTarget {
    UnitArg(u16),
    NodeSlot(usize),
    OverlayRoot,
}

impl ParentTarget {
    pub(crate) fn to_planned(self) -> PlannedParent {
        match self {
            Self::UnitArg(_) => PlannedParent::UnitArg,
            Self::NodeSlot(s) => PlannedParent::NodeSlot(s),
            Self::OverlayRoot => PlannedParent::OverlayRoot,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum AnchorTarget {
    UnitArg(u16),
    Zero,
    NodeSlot(usize),
    NegRegionSlot(usize),
}

impl AnchorTarget {
    pub(crate) fn to_planned(self) -> PlannedAnchor {
        match self {
            Self::UnitArg(_) => PlannedAnchor::UnitArg,
            Self::Zero => PlannedAnchor::Zero,
            Self::NodeSlot(s) => PlannedAnchor::NodeSlot(s),
            Self::NegRegionSlot(rs) => PlannedAnchor::NegRegionSlot(rs),
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[allow(clippy::enum_variant_names)]
pub(crate) enum MountRoot {
    NodeSlot {
        slot: usize,
        destroy_on_unmount: bool,
    },
    RegionSlot(usize),
    ChildHandleSlot(usize),
}

impl MountRoot {
    pub(crate) fn to_planned(self) -> PlannedRoot {
        match self {
            Self::NodeSlot {
                slot,
                destroy_on_unmount,
            } => PlannedRoot::NodeSlot {
                slot,
                destroy_on_unmount,
            },
            Self::RegionSlot(rs) => PlannedRoot::RegionSlot(rs),
            Self::ChildHandleSlot(s) => PlannedRoot::ChildHandleSlot(s),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DirectTextChunk {
    Static(String),
    Expr(Range<usize>),
    /// Expression inside a template literal or string `+` concatenation:
    /// uses JS string coercion (`"" + v`), preserving `"false"`, `"true"`, `"null"`, `"undefined"`.
    StrExpr(Range<usize>),
    Cond {
        cond: Range<usize>,
        then_parts: Vec<DirectTextChunk>,
        else_parts: Vec<DirectTextChunk>,
    },
}

// ============================================================================
// Planned Views IR (Output of `ViewPlanner`, Verified Before `ViewEmitter`)
// ============================================================================

#[derive(Clone, Debug)]
pub(crate) struct PlannedRootMeta {
    pub root_unit_id: usize,
    pub module_id: ModuleId,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub(crate) struct PlannedHandlerArm {
    pub ev_mask: i32,
    pub mod_id: ModuleId,
    pub arrow_fn_id: FunctionId,
    pub outer_env: ViewEnv,
    /// Pre-allocated capture slots in exact traversal order for `ViewEmitter`.
    pub cap_num_slots: Vec<usize>,
    pub cap_str_slots: Vec<usize>,
    pub val_slots: Vec<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StylePropPatchMode {
    /// Immediate `setProp` on both mount and patch.
    Snap,
    /// `setProp` on mount, static `ui.animate(id, propId, v, durMs, easing, delayMs)` on patch.
    Animate {
        dur_ms: u16,
        easing: u8,
        delay_ms: u16,
    },
    /// `setProp` on mount, runtime `__pui_styleProp(id, propId, v, currentStyleId)` on patch.
    DynamicStyle { style_num_slot: usize },
}

#[derive(Clone, Debug)]
enum NodeStyleBindingInfo {
    Static(i32),
    Cartesian {
        style_num_slot: usize,
        combo_style_ids: Vec<i32>,
    },
    DynamicExpr {
        style_num_slot: usize,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum PlannedOp {
    PreambleLocalFieldInit {
        field_slot: LocalFieldSlot,
        mod_id: ModuleId,
        fn_id: FunctionId,
        val_range: Range<usize>,
        env: ViewEnv,
    },
    PreambleLinearFind {
        find_id: usize,
        mod_id: ModuleId,
        fn_id: FunctionId,
        call_range: Range<usize>,
        env: ViewEnv,
    },
    PreambleExpr {
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: ViewEnv,
    },
    MultiReturnRegion {
        region_slot: usize,
        mod_id: ModuleId,
        fn_id: FunctionId,
        preamble_end: usize,
        return_jsx_sites: Vec<(usize, usize, usize)>,
        branch_unit_ids: Vec<Option<usize>>,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: ViewEnv,
    },
    HostCreate {
        node_slot: usize,
        inner_node_slot: Option<usize>,
        kind: IntrinsicKind,
        host_type: i32,
        static_style_id: Option<i32>,
        parent: ParentTarget,
        anchor: AnchorTarget,
    },
    DynamicClass {
        node_slot: usize,
        style_num_slot: usize,
        mod_id: ModuleId,
        compiled_class: CompiledClassAttr,
        env: ViewEnv,
    },
    StyleObject {
        node_slot: usize,
        eff_mod: ModuleId,
        eff_fn: FunctionId,
        fields: Vec<(i32, usize, Range<usize>, StylePropPatchMode)>,
        env: ViewEnv,
    },
    DebugName {
        node_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        value: FrontEndJsxAttrValue,
        env: ViewEnv,
    },
    HitRect {
        node_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        value: FrontEndJsxAttrValue,
        env: ViewEnv,
    },
    Focusable {
        node_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        attr: Option<FrontEndJsxAttrValue>,
        force: bool,
        env: ViewEnv,
    },
    ImageSrc {
        node_slot: usize,
        tex_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        value: FrontEndJsxAttrValue,
        env: ViewEnv,
    },
    NumericProp {
        node_slot: usize,
        prop_id: i32,
        num_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        value: FrontEndJsxAttrValue,
        env: ViewEnv,
    },
    HoistedEvents {
        node_slot: usize,
        group_id: i32,
        combined_mask: i32,
        arms: Vec<PlannedHandlerArm>,
    },
    TextStatic {
        node_slot: usize,
        text: String,
    },
    TextDirectE3 {
        node_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        chunks: Vec<DirectTextChunk>,
        dyn_val_slots: Vec<usize>,
        env: ViewEnv,
    },
    TextDynamic {
        node_slot: usize,
        txt_val_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        children: Vec<FrontEndJsxChild>,
        env: ViewEnv,
    },
    TextInputWiring {
        node_slot: usize,
        inner_text_slot: usize,
        disp_val_slot: usize,
        raw_val_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        value_attr: Option<FrontEndJsxAttrValue>,
        placeholder_attr: Option<FrontEndJsxAttrValue>,
        is_password: bool,
        is_disabled: bool,
        env: ViewEnv,
    },
    ScrollWiring {
        node_slot: usize,
        inner_content_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        horizontal: bool,
        content_h: Option<FrontEndJsxAttrValue>,
        viewport_h: Option<FrontEndJsxAttrValue>,
        init_off: Option<FrontEndJsxAttrValue>,
        env: ViewEnv,
    },
    InlineCondRegion {
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        cond_range: Range<usize>,
        else_unit_id: Option<usize>,
        then_unit_id: Option<usize>,
        keep_alive: bool,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: ViewEnv,
    },
    InlineMultiBranchRegion {
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        arm_conds: Vec<(Range<usize>, i32)>,
        fb_idx: i32,
        branch_unit_ids: Vec<Option<usize>>,
        keep_alive: bool,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: ViewEnv,
    },
    DeferRegion {
        loc_slot: usize,
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        frames_attr: Option<FrontEndJsxAttrValue>,
        else_unit_id: Option<usize>,
        then_unit_id: Option<usize>,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: ViewEnv,
    },
    SwitchRegion {
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        match_conds: Vec<Range<usize>>,
        fb_idx: i32,
        branch_unit_ids: Vec<Option<usize>>,
        keep_alive: bool,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: ViewEnv,
    },
    ForRegion {
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        each_range: Range<usize>,
        each_bv: Option<BoundValue>,
        linear_arr_chain: Option<Vec<String>>,
        is_linear_heap_arr: bool,
        key_arrow: Option<(ModuleId, FunctionId)>,
        key_field_info: Option<(String, bool)>,
        is_string_key: bool,
        where_arrow: Option<(ModuleId, FunctionId)>,
        row_uses_pos_idx: bool,
        non_model_source_val_slot: Option<usize>,
        row_unit_id: usize,
        takes_src_arr_arg: bool,
        row_read_paths_d0: BTreeSet<ModelPath>,
        fb_unit_opt: Option<(usize, usize)>,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: ViewEnv,
    },
    IndexRegion {
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        each_range: Range<usize>,
        is_count_mode: bool,
        idx_row_unit_id: usize,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: ViewEnv,
    },
    FocusScope {
        scope_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        scope_attr: Option<FrontEndJsxAttrValue>,
        trap: bool,
        env: ViewEnv,
    },
    ChildComponent {
        child_unit_id: usize,
        child_inst_slot: usize,
        child_node_slot: usize,
        parent: ParentTarget,
        anchor: AnchorTarget,
    },
    LinkSiblingAnchors {
        roots: Vec<MountRoot>,
        outer_anchor: AnchorTarget,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct PlannedUnitBody {
    pub unit_id: usize,
    pub comp_type_id: i32,
    pub mount_name: String,
    pub patch_name: String,
    pub unmount_name: String,
    pub ctx_arg_count: u16,
    pub ctx_arg_hints: Vec<(String, TsTypeHint)>,
    pub mod_id: ModuleId,
    pub span: Span,
    pub has_local_state: bool,
    /// Pre-allocated `__pui_VALS` slot per preamble `(scope_id, ir_loc)` written in this unit.
    pub preamble_val_offs: BTreeMap<(usize, u16), usize>,
    pub ops: Vec<PlannedOp>,
}

pub(crate) struct PlannedViews {
    pub view_plan: ViewPlan,
    pub root_meta: Option<PlannedRootMeta>,
    pub unit_bodies: Vec<PlannedUnitBody>,
    pub preamble_local_keys: BTreeSet<(usize, usize, u16)>,
    pub preamble_scalar_kinds: BTreeMap<(usize, usize, u16), FlatScalarKind>,
    pub linear_find_keys: BTreeSet<(usize, usize)>,
    pub next_unit_id: usize,
}

// ============================================================================
// Pure Read-Only IR & JSX Analysis Helpers Shared by Planner and Emitter
// ============================================================================

#[derive(Clone, Copy)]
pub(crate) struct ViewAnalysis<'a> {
    pub prog: &'a LinkedProgram,
    pub layout: &'a ModelLayout,
}

// ============================================================================
// Builder-Free `UnitPlanBuilder` & `ViewPlanner`
// ============================================================================

struct UnitPlanBuilder {
    unit_id: usize,
    comp_type_id: i32,
    mount_name: String,
    patch_name: String,
    unmount_name: String,
    ctx_arg_count: u16,
    ctx_arg_hints: Vec<(String, TsTypeHint)>,
    node_slots: usize,
    num_slots: usize,
    val_slots: usize,
    cap_num_slots: usize,
    cap_str_slots: usize,
    loc_num_slots: usize,
    loc_str_slots: usize,
    read_paths_d0: BTreeSet<ModelPath>,
    has_local_state: bool,
    preamble_val_offs: BTreeMap<(usize, u16), usize>,
    plan_label: String,
    plan_nodes: Vec<PlannedNode>,
    plan_bindings: Vec<PlannedBinding>,
    plan_handlers: Vec<PlannedHandler>,
    plan_regions: Vec<PlannedRegion>,
    plan_child_units: Vec<PlannedChildUnit>,
    plan_registrations: Vec<PlannedRegistration>,
    ops: Vec<PlannedOp>,
}

impl UnitPlanBuilder {
    fn alloc_node_slot(&mut self) -> usize {
        let s = self.node_slots;
        self.node_slots += 1;
        s
    }
    fn alloc_num_slot(&mut self) -> usize {
        let s = self.num_slots;
        self.num_slots += 1;
        s
    }
    fn alloc_val_slot(&mut self) -> usize {
        let s = self.val_slots;
        self.val_slots += 1;
        s
    }
    fn alloc_cap_num_slot(&mut self) -> usize {
        let s = self.cap_num_slots;
        self.cap_num_slots += 1;
        s
    }
    fn alloc_cap_str_slot(&mut self) -> usize {
        let s = self.cap_str_slots;
        self.cap_str_slots += 1;
        s
    }
    fn alloc_loc_num_slot(&mut self) -> usize {
        let s = self.loc_num_slots;
        self.loc_num_slots += 1;
        self.has_local_state = true;
        s
    }
    fn alloc_loc_str_slot(&mut self) -> usize {
        let s = self.loc_str_slots;
        self.loc_str_slots += 1;
        self.has_local_state = true;
        s
    }
    fn mount_parent_arg(&self) -> u16 {
        1 + self.ctx_arg_count
    }
    fn mount_anchor_arg(&self) -> u16 {
        2 + self.ctx_arg_count
    }
}

struct ViewPlanner<'a> {
    a: ViewAnalysis<'a>,
    summaries: &'a ProgramSummaries,
    dirty: &'a DirtyAllocation,
    styles: &'a ProgramStyles,
    tx_out: &'a CompiledTransactions,
    root_ty: ModelType,
    host_encoding: HostEncoding,
    next_unit_id: usize,
    next_group_id: i32,
    next_find_id: usize,
    next_scope_id: usize,
    view_plan: ViewPlan,
    unit_bodies: Vec<PlannedUnitBody>,
    preamble_local_keys: BTreeSet<(usize, usize, u16)>,
    preamble_scalar_kinds: BTreeMap<(usize, usize, u16), FlatScalarKind>,
    linear_find_keys: BTreeSet<(usize, usize)>,
}

/// Pure, builder-free planning pass (`Implementation §2.12`, Step 5).
/// Produces a complete [`ViewPlan`] and per-unit [`PlannedUnitBody`] op lists with zero
/// `StackFnBuilder` handles and zero `ModuleIrLinker` allocations.
pub(crate) fn plan_views(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    styles: &ProgramStyles,
    tx_out: &CompiledTransactions,
    host_encoding: HostEncoding,
) -> Result<PlannedViews, String> {
    let root_ty = layout
        .root_type
        .clone()
        .unwrap_or(ModelType::PermissivePlain);

    let mut planner = ViewPlanner {
        a: ViewAnalysis { prog, layout },
        summaries,
        dirty,
        styles,
        tx_out,
        root_ty,
        host_encoding,
        next_unit_id: 1,
        next_group_id: 1,
        next_find_id: 1,
        next_scope_id: 1,
        view_plan: ViewPlan::default(),
        unit_bodies: Vec::new(),
        preamble_local_keys: BTreeSet::new(),
        preamble_scalar_kinds: BTreeMap::new(),
        linear_find_keys: BTreeSet::new(),
    };

    let mut root_meta = None;
    if let Some(app) = prog.app.as_ref()
        && let Some(ResolvedSymbol::Component(root_cid)) = app.view_sym
    {
        let root_comp = &prog.components[root_cid];
        let mut root_env = ViewEnv::default();
        root_env.args.insert(
            0,
            BoundValue::ModelPath {
                steps: Vec::new(),
                ty: Some(planner.root_ty.clone()),
                key_field: None,
            },
        );
        let root_unit_id = planner.plan_component_unit(
            &root_comp.local_name,
            root_comp.module_id,
            root_comp.fn_id,
            root_comp.span,
            &[],
            &mut root_env,
            dirty.component_root_subtree_masks.get(root_cid).cloned(),
            None,
            true,
        )?;
        planner.view_plan.root_unit_id = Some(root_unit_id);
        root_meta = Some(PlannedRootMeta {
            root_unit_id,
            module_id: root_comp.module_id,
            span: root_comp.span,
        });
    }

    Ok(PlannedViews {
        view_plan: planner.view_plan,
        root_meta,
        unit_bodies: planner.unit_bodies,
        preamble_local_keys: planner.preamble_local_keys,
        preamble_scalar_kinds: planner.preamble_scalar_kinds,
        linear_find_keys: planner.linear_find_keys,
        next_unit_id: planner.next_unit_id,
    })
}

impl<'a> ViewPlanner<'a> {
    fn open_unit_plan(
        &mut self,
        label: &str,
        ctx_arg_hints: &[(String, TsTypeHint)],
    ) -> UnitPlanBuilder {
        let uid = self.next_unit_id;
        self.next_unit_id += 1;
        UnitPlanBuilder {
            unit_id: uid,
            comp_type_id: (100 + uid) as i32,
            mount_name: format!("$M{uid}"),
            patch_name: format!("$P{uid}"),
            unmount_name: format!("$U{uid}"),
            ctx_arg_count: ctx_arg_hints.len() as u16,
            ctx_arg_hints: ctx_arg_hints.to_vec(),
            node_slots: 0,
            num_slots: 0,
            val_slots: 0,
            cap_num_slots: 0,
            cap_str_slots: 0,
            loc_num_slots: 0,
            loc_str_slots: 0,
            read_paths_d0: BTreeSet::new(),
            has_local_state: false,
            preamble_val_offs: BTreeMap::new(),
            plan_label: label.to_owned(),
            plan_nodes: Vec::new(),
            plan_bindings: Vec::new(),
            plan_handlers: Vec::new(),
            plan_regions: Vec::new(),
            plan_child_units: Vec::new(),
            plan_registrations: Vec::new(),
            ops: Vec::new(),
        }
    }

    fn finalize_unit_plan(
        &mut self,
        mut unit: UnitPlanBuilder,
        roots: &[MountRoot],
        mod_id: ModuleId,
        span: Span,
        override_subtree_mask: Option<DirtyMask>,
        report_name: &str,
        is_component: bool,
    ) -> usize {
        let frag_region_num_slot = if roots.len() > 1 {
            Some(unit.alloc_num_slot())
        } else {
            None
        };

        let direct_mask = self
            .dirty
            .domains
            .first()
            .map(|d| d.read_mask_for(&unit.read_paths_d0))
            .unwrap_or_default();
        let has_override_subtree_mask = override_subtree_mask.is_some();
        let computed_mask = if let Some(mut ov) = override_subtree_mask {
            ov.union_with(&direct_mask);
            ov
        } else {
            direct_mask
        };

        let uid = unit.unit_id;
        let mut unit_plan = ViewUnitPlan {
            unit_id: uid,
            label: if report_name.is_empty() {
                unit.plan_label.clone()
            } else {
                report_name.to_owned()
            },
            is_component,
            comp_type_id: unit.comp_type_id,
            ctx_arg_count: unit.ctx_arg_count,
            slot_counts: UnitSlotCounts {
                nodes: unit.node_slots,
                nums: unit.num_slots,
                vals: unit.val_slots,
                cap_nums: unit.cap_num_slots,
                cap_strs: unit.cap_str_slots,
                loc_nums: unit.loc_num_slots,
                loc_strs: unit.loc_str_slots,
            },
            nodes: unit.plan_nodes,
            roots: roots.iter().map(|r| r.to_planned()).collect(),
            frag_region_num_slot,
            bindings: unit.plan_bindings,
            handlers: unit.plan_handlers,
            regions: unit.plan_regions,
            child_units: unit.plan_child_units,
            registrations: unit.plan_registrations,
            direct_read_paths_d0: unit.read_paths_d0,
            subtree_mask: computed_mask,
            has_override_subtree_mask,
            emitted_cleanups: Vec::new(),
        };
        unit_plan.emitted_cleanups = unit_plan.derive_expected_cleanups();

        let body = PlannedUnitBody {
            unit_id: uid,
            comp_type_id: unit.comp_type_id,
            mount_name: unit.mount_name,
            patch_name: unit.patch_name,
            unmount_name: unit.unmount_name,
            ctx_arg_count: unit.ctx_arg_count,
            ctx_arg_hints: unit.ctx_arg_hints,
            mod_id,
            span,
            has_local_state: unit.has_local_state,
            preamble_val_offs: unit.preamble_val_offs,
            ops: unit.ops,
        };
        self.view_plan.units.push(unit_plan);
        self.unit_bodies.push(body);
        uid
    }

    fn plan_component_unit(
        &mut self,
        label: &str,
        mod_id: ModuleId,
        fn_id: FunctionId,
        span: Span,
        ctx_arg_hints: &[(String, TsTypeHint)],
        env: &mut ViewEnv,
        override_subtree_mask: Option<DirtyMask>,
        parent_reads: Option<&mut BTreeSet<ModelPath>>,
        is_app_component: bool,
    ) -> Result<usize, String> {
        let mut unit = self.open_unit_plan(label, ctx_arg_hints);
        let m_parent = unit.mount_parent_arg();
        let m_anchor = unit.mount_anchor_arg();
        let roots = self.plan_function_jsx_body(
            &mut unit,
            mod_id,
            fn_id,
            env,
            ParentTarget::UnitArg(m_parent),
            AnchorTarget::UnitArg(m_anchor),
        )?;
        self.plan_link_sibling_anchors(&mut unit, &roots, AnchorTarget::UnitArg(m_anchor));
        if let Some(pr) = parent_reads {
            pr.extend(unit.read_paths_d0.iter().cloned());
        }
        Ok(self.finalize_unit_plan(
            unit,
            &roots,
            mod_id,
            span,
            override_subtree_mask,
            label,
            is_app_component,
        ))
    }

    fn plan_jsx_payload_unit(
        &mut self,
        label: &str,
        payload: &SlotPayload,
        ctx_arg_hints: &[(String, TsTypeHint)],
        extra_bindings: &[(u16, BoundValue)],
        span: Span,
        parent_reads: &mut BTreeSet<ModelPath>,
    ) -> Result<usize, String> {
        let mut unit = self.open_unit_plan(label, ctx_arg_hints);
        let m_parent = unit.mount_parent_arg();
        let m_anchor = unit.mount_anchor_arg();

        let (mod_id, roots) = match payload {
            SlotPayload::JsxNode {
                mod_id,
                owner_fn,
                node_id,
                env,
            } => {
                let mut sub_env = (**env).clone();
                for (a, bv) in extra_bindings {
                    sub_env.args.insert(*a, bv.clone());
                }
                let rs = self.plan_jsx_node(
                    &mut unit,
                    *mod_id,
                    *owner_fn,
                    *node_id,
                    &mut sub_env,
                    ParentTarget::UnitArg(m_parent),
                    AnchorTarget::UnitArg(m_anchor),
                )?;
                (*mod_id, rs)
            }
            SlotPayload::JsxChildren {
                mod_id,
                owner_fn,
                children,
                env,
            } => {
                let mut sub_env = (**env).clone();
                for (a, bv) in extra_bindings {
                    sub_env.args.insert(*a, bv.clone());
                }
                let rs = self.plan_jsx_children_list(
                    &mut unit,
                    *mod_id,
                    *owner_fn,
                    children,
                    &mut sub_env,
                    ParentTarget::UnitArg(m_parent),
                    AnchorTarget::UnitArg(m_anchor),
                )?;
                (*mod_id, rs)
            }
            SlotPayload::RenderArrow {
                mod_id,
                arrow_fn_id,
                env,
            } => {
                let mut sub_env = self.a.derive_child_closure_env(*mod_id, *arrow_fn_id, env);
                for (a, bv) in extra_bindings {
                    sub_env.args.insert(*a, bv.clone());
                }
                let rs = self.plan_function_jsx_body(
                    &mut unit,
                    *mod_id,
                    *arrow_fn_id,
                    &mut sub_env,
                    ParentTarget::UnitArg(m_parent),
                    AnchorTarget::UnitArg(m_anchor),
                )?;
                (*mod_id, rs)
            }
        };
        self.plan_link_sibling_anchors(&mut unit, &roots, AnchorTarget::UnitArg(m_anchor));
        parent_reads.extend(unit.read_paths_d0.iter().cloned());
        Ok(self.finalize_unit_plan(unit, &roots, mod_id, span, None, label, false))
    }

    fn plan_link_sibling_anchors(
        &self,
        unit: &mut UnitPlanBuilder,
        roots: &[MountRoot],
        outer_anchor: AnchorTarget,
    ) {
        let has_non_tail_region = roots.iter().enumerate().any(|(i, s)| {
            matches!(s, MountRoot::RegionSlot(_))
                && (i + 1 < roots.len() || !matches!(outer_anchor, AnchorTarget::Zero))
        });
        if !has_non_tail_region {
            return;
        }
        let mut next_anc = outer_anchor;
        for &sib in roots.iter().rev() {
            match sib {
                MountRoot::RegionSlot(rslot) => {
                    if !matches!(next_anc, AnchorTarget::Zero)
                        && let Some(reg) = unit
                            .plan_regions
                            .iter_mut()
                            .rev()
                            .find(|r| r.region_num_slot == rslot)
                    {
                        reg.anchor = next_anc.to_planned();
                    }
                    next_anc = AnchorTarget::NegRegionSlot(rslot);
                }
                MountRoot::NodeSlot { slot, .. } | MountRoot::ChildHandleSlot(slot) => {
                    next_anc = AnchorTarget::NodeSlot(slot);
                }
            }
        }
        unit.ops.push(PlannedOp::LinkSiblingAnchors {
            roots: roots.to_vec(),
            outer_anchor,
        });
    }

    fn plan_function_jsx_body(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        env.scope_id = self.next_scope_id;
        self.next_scope_id += 1;
        self.a.bind_function_param_locals(mod_id, fn_id, env);

        let (return_jsx_sites, param_init_end) = {
            let tree = &self.a.prog.modules[mod_id].tree;
            let func = &tree.functions[fn_id];
            let p_end = func
                .ops
                .iter()
                .position(|s| matches!(s.op, IrOp::ParameterInitializationEnd))
                .map_or(0, |p| p + 1);
            let mut sites: Vec<(usize, usize, usize)> = Vec::new();
            for (idx, sop) in func.ops.iter().enumerate() {
                if let IrOp::UiJsx(jid) = sop.op
                    && idx + 1 < func.ops.len()
                    && matches!(func.ops[idx + 1].op, IrOp::Bytecode(Instruction::Return))
                {
                    let jsx_start =
                        find_jsx_subtree_start_op(tree, fn_id, jid as usize).unwrap_or(idx);
                    sites.push((jsx_start, idx, jid as usize));
                }
            }
            (sites, p_end)
        };

        if return_jsx_sites.is_empty() {
            let ret_pos = self.a.prog.modules[mod_id].tree.functions[fn_id]
                .ops
                .iter()
                .rposition(|s| matches!(s.op, IrOp::Bytecode(Instruction::Return)));
            if let Some(rp) = ret_pos
                && rp > param_init_end
            {
                let trimmed = self.a.trim_ir_range(mod_id, fn_id, param_init_end..rp);
                if !trimmed.is_empty()
                    && let Some(slot_res) = self.try_plan_slot_invocation(
                        unit, mod_id, fn_id, trimmed, env, parent, anchor,
                    )?
                {
                    return Ok(slot_res);
                }
            }
            return Ok(Vec::new());
        }

        if return_jsx_sites.len() == 1 {
            let (jsx_start, _jsx_op, jsx_node_id) = return_jsx_sites[0];
            if jsx_start > param_init_end {
                self.plan_preamble_statements(unit, mod_id, fn_id, param_init_end..jsx_start, env)?;
            }
            return self.plan_jsx_node(unit, mod_id, fn_id, jsx_node_id, env, parent, anchor);
        }

        let first_jsx_start = return_jsx_sites[0].0;
        let preamble_end =
            self.a
                .find_safe_preamble_end(mod_id, fn_id, param_init_end, first_jsx_start);
        if preamble_end > param_init_end {
            self.plan_preamble_statements(unit, mod_id, fn_id, param_init_end..preamble_end, env)?;
        }

        let span = self.a.prog.modules[mod_id].tree.functions[fn_id]
            .source
            .span;
        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let mut branch_unit_ids: Vec<Option<usize>> = Vec::with_capacity(return_jsx_sites.len());
        for (b_idx, &(_, _, jsx_node_id)) in return_jsx_sites.iter().enumerate() {
            let payload = SlotPayload::JsxNode {
                mod_id,
                owner_fn: fn_id,
                node_id: jsx_node_id,
                env: Rc::new(env.clone()),
            };
            let b_label = format!("retbr{b_idx}_n{jsx_node_id}");
            let buid = self.plan_jsx_payload_unit(
                &b_label,
                &payload,
                &parent_ctx_hints,
                &[],
                span,
                &mut unit.read_paths_d0,
            )?;
            branch_unit_ids.push(Some(buid));
        }

        // Analyze selector condition reads between `preamble_end` and end of function, skipping JSX subtrees
        let ops_len = self.a.prog.modules[mod_id].tree.functions[fn_id].ops.len();
        let mut sel_ranges: Vec<Range<usize>> = Vec::new();
        let mut cur = preamble_end;
        for &(jsx_start, jsx_op, _) in &return_jsx_sites {
            if jsx_start > cur {
                sel_ranges.push(cur..jsx_start);
            }
            cur = (jsx_op + 2).min(ops_len);
        }
        if cur < ops_len {
            sel_ranges.push(cur..ops_len);
        }
        for sr in sel_ranges {
            self.analyze_expr_reads_and_locals(unit, mod_id, fn_id, sr, env, 0);
        }

        let region_slot = unit.alloc_num_slot();
        unit.ops.push(PlannedOp::MultiReturnRegion {
            region_slot,
            mod_id,
            fn_id,
            preamble_end,
            return_jsx_sites,
            branch_unit_ids: branch_unit_ids.clone(),
            parent,
            anchor,
            env: env.clone(),
        });
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::MultiReturn,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: branch_unit_ids,
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn plan_jsx_node(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_id: usize,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let node = self.a.prog.modules[mod_id].tree.jsx_views[node_id].clone();
        let Some(tag_name) = node.tag.clone() else {
            return self.plan_jsx_children_list(
                unit,
                mod_id,
                owner_fn,
                &node.children,
                env,
                parent,
                anchor,
            );
        };

        let tag_sym = self.a.resolve_jsx_tag_symbol(mod_id, &tag_name);
        match tag_sym {
            Some(ResolvedSymbol::Intrinsic(ik)) if ik.host_node_type().is_some() => {
                let slot = self.plan_host_element(
                    unit, mod_id, owner_fn, node_id, &node, ik, env, parent, anchor,
                )?;
                Ok(vec![MountRoot::NodeSlot {
                    slot,
                    destroy_on_unmount: true,
                }])
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionShow)) => {
                self.plan_show_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionSwitch)) => {
                self.plan_switch_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionFor)) => {
                self.plan_for_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionIndex)) => {
                self.plan_index_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionPortal)) => {
                let overlay_roots = self.plan_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    ParentTarget::OverlayRoot,
                    AnchorTarget::Zero,
                )?;
                self.plan_link_sibling_anchors(unit, &overlay_roots, AnchorTarget::Zero);
                for root in overlay_roots.iter().rev() {
                    if let MountRoot::NodeSlot {
                        slot,
                        destroy_on_unmount: true,
                    } = *root
                        && let Some(pn) = unit.plan_nodes.iter_mut().find(|n| n.slot == slot)
                    {
                        pn.is_portal_root = true;
                    }
                }
                Ok(Vec::new())
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionDefer)) => {
                self.plan_defer_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionErrorBoundary)) => self
                .plan_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    parent,
                    anchor,
                ),
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionFocusRegion)) => {
                self.plan_focus_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionVirtualList)) => {
                if let Some(kit_cid) = self.a.prog.components.iter().position(|c| {
                    c.local_name == "VirtualList"
                        && self.a.prog.modules[c.module_id]
                            .logical_path
                            .ends_with("/kit.tsx")
                }) {
                    return self.plan_child_component_call(
                        unit, mod_id, owner_fn, &node, kit_cid, env, parent, anchor,
                    );
                }
                Ok(Vec::new())
            }
            Some(ResolvedSymbol::Component(comp_id)) => self.plan_child_component_call(
                unit, mod_id, owner_fn, &node, comp_id, env, parent, anchor,
            ),
            _ => {
                let slot = self.plan_host_element(
                    unit,
                    mod_id,
                    owner_fn,
                    node_id,
                    &node,
                    IntrinsicKind::ElemView,
                    env,
                    parent,
                    anchor,
                )?;
                Ok(vec![MountRoot::NodeSlot {
                    slot,
                    destroy_on_unmount: true,
                }])
            }
        }
    }

    fn plan_jsx_children_list(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        children: &[FrontEndJsxChild],
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let mut all_roots = Vec::new();
        for ch in children {
            match ch {
                FrontEndJsxChild::Element(cid) => {
                    let mut rs =
                        self.plan_jsx_node(unit, mod_id, owner_fn, *cid, env, parent, anchor)?;
                    all_roots.append(&mut rs);
                }
                FrontEndJsxChild::Text { .. } => {}
                FrontEndJsxChild::Expr {
                    mark_expr_id: Some(eid),
                    span,
                    ..
                } => {
                    let mut rs = self.plan_jsx_expr_child(
                        unit, mod_id, owner_fn, *eid, *span, env, parent, anchor,
                    )?;
                    all_roots.append(&mut rs);
                }
                FrontEndJsxChild::Expr { .. } => {}
            }
        }
        Ok(all_roots)
    }

    fn plan_jsx_expr_child(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        mark_expr_id: u32,
        span: Span,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let Some(raw_range) = self.a.prog.modules[mod_id]
            .tree
            .ui_meta
            .locate_jsx_expr_ops(
                &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                mark_expr_id,
            )
        else {
            return Ok(Vec::new());
        };
        let range = self.a.trim_ir_range(mod_id, owner_fn, raw_range);
        if range.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(slot_res) = self.try_plan_slot_invocation(
            unit,
            mod_id,
            owner_fn,
            range.clone(),
            env,
            parent,
            anchor,
        )? {
            return Ok(slot_res);
        }

        let single_jsx = {
            let ops = &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops;
            ops.get(range.end - 1).and_then(|s| match s.op {
                IrOp::UiJsx(jid) if range.len() == 1 => Some(jid as usize),
                _ => None,
            })
        };
        if let Some(jid) = single_jsx {
            return self.plan_jsx_node(unit, mod_id, owner_fn, jid, env, parent, anchor);
        }

        if let Some((cond_range, then_jsx_id)) =
            self.a
                .match_logical_and_jsx(mod_id, owner_fn, range.clone())
        {
            if let Some(const_b) =
                self.a
                    .try_eval_static_bool(mod_id, owner_fn, cond_range.clone(), env)
            {
                if const_b {
                    return self.plan_jsx_node(
                        unit,
                        mod_id,
                        owner_fn,
                        then_jsx_id,
                        env,
                        parent,
                        anchor,
                    );
                }
                return Ok(Vec::new());
            }
            let then_payload = SlotPayload::JsxNode {
                mod_id,
                owner_fn,
                node_id: then_jsx_id,
                env: Rc::new(env.clone()),
            };
            return self.plan_inline_conditional_region(
                unit,
                mod_id,
                owner_fn,
                cond_range,
                Some(then_payload),
                Vec::new(),
                None,
                false,
                span,
                env,
                parent,
                anchor,
            );
        }

        if let Some((arms, else_opt)) =
            self.a
                .match_ternary_jsx_chain(mod_id, owner_fn, range.clone(), env)
        {
            if arms.len() == 1 {
                let (cond_range, then_opt) = arms.into_iter().next().unwrap();
                if let Some(const_b) =
                    self.a
                        .try_eval_static_bool(mod_id, owner_fn, cond_range.clone(), env)
                {
                    let chosen = if const_b { then_opt } else { else_opt };
                    if let Some(pl) = chosen {
                        return self.plan_slot_payload_inline(unit, &pl, &[], parent, anchor);
                    }
                    return Ok(Vec::new());
                }
                return self.plan_inline_conditional_region(
                    unit,
                    mod_id,
                    owner_fn,
                    cond_range,
                    then_opt,
                    Vec::new(),
                    else_opt,
                    false,
                    span,
                    env,
                    parent,
                    anchor,
                );
            }
            return self.plan_inline_multi_branch_region(
                unit, mod_id, owner_fn, arms, else_opt, false, span, env, parent, anchor,
            );
        }

        Ok(Vec::new())
    }

    fn plan_slot_payload_inline(
        &mut self,
        unit: &mut UnitPlanBuilder,
        payload: &SlotPayload,
        call_args: &[BoundValue],
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        match payload {
            SlotPayload::JsxNode {
                mod_id,
                owner_fn,
                node_id,
                env,
            } => {
                let mut sub_env = (**env).clone();
                self.plan_jsx_node(
                    unit,
                    *mod_id,
                    *owner_fn,
                    *node_id,
                    &mut sub_env,
                    parent,
                    anchor,
                )
            }
            SlotPayload::JsxChildren {
                mod_id,
                owner_fn,
                children,
                env,
            } => {
                let mut sub_env = (**env).clone();
                self.plan_jsx_children_list(
                    unit,
                    *mod_id,
                    *owner_fn,
                    children,
                    &mut sub_env,
                    parent,
                    anchor,
                )
            }
            SlotPayload::RenderArrow {
                mod_id,
                arrow_fn_id,
                env,
            } => {
                let mut sub_env = self.a.derive_child_closure_env(*mod_id, *arrow_fn_id, env);
                for (i, bv) in call_args.iter().enumerate() {
                    sub_env.args.insert(i as u16, bv.clone());
                }
                self.plan_function_jsx_body(
                    unit,
                    *mod_id,
                    *arrow_fn_id,
                    &mut sub_env,
                    parent,
                    anchor,
                )
            }
        }
    }

    fn try_plan_slot_invocation(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        range: Range<usize>,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Option<Vec<MountRoot>>, String> {
        if let Some(BoundValue::SlotTemplate(pl)) =
            self.a
                .resolve_bound_value_of_slice(mod_id, owner_fn, range.clone(), env)
        {
            let res = self.plan_slot_payload_inline(unit, &pl, &[], parent, anchor)?;
            return Ok(Some(res));
        }
        if matches!(
            self.a
                .resolve_bound_value_of_slice(mod_id, owner_fn, range.clone(), env),
            Some(BoundValue::ConstUndefined)
        ) {
            return Ok(Some(Vec::new()));
        }

        let thunk_arrow = {
            let func = &self.a.prog.modules[mod_id].tree.functions[owner_fn];
            if range.len() == 1
                && let IrOp::MakeClosure(c_idx) = func.ops[range.start].op
                && let Some(IrConstant::Child(cfid)) = func.constants.get(c_idx as usize)
            {
                Some(*cfid)
            } else {
                None
            }
        };
        if let Some(cfid) = thunk_arrow {
            let mut sub_env = self.a.derive_child_closure_env(mod_id, cfid, env);
            let ret_slice = {
                let cfunc = &self.a.prog.modules[mod_id].tree.functions[cfid];
                let end = cfunc
                    .ops
                    .iter()
                    .position(|s| matches!(s.op, IrOp::Bytecode(Instruction::Return)))
                    .unwrap_or(cfunc.ops.len());
                0..end
            };
            let trimmed = self.a.trim_ir_range(mod_id, cfid, ret_slice);
            if let Some(res) = self.try_plan_slot_invocation(
                unit,
                mod_id,
                cfid,
                trimmed,
                &mut sub_env,
                parent,
                anchor,
            )? {
                return Ok(Some(res));
            }
            let res =
                self.plan_function_jsx_body(unit, mod_id, cfid, &mut sub_env, parent, anchor)?;
            return Ok(Some(res));
        }

        let call_parsed = {
            let func = &self.a.prog.modules[mod_id].tree.functions[owner_fn];
            let ops = &func.ops;
            if range.len() >= 3
                && let IrOp::Bytecode(Instruction::CallMethod(argc_u16)) = ops[range.end - 1].op
            {
                let mut found = None;
                for p in (range.start + 1)..(range.end - 1) {
                    if let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[p].op
                        && let Some(pname) = ir_const_string(func, kc)
                        && let Some(arg_slices) = split_balanced_arg_slices(
                            ops,
                            (p + 1)..(range.end - 1),
                            usize::from(argc_u16),
                        )
                    {
                        found = Some((Some((range.start..p, pname)), arg_slices));
                        break;
                    }
                }
                found
            } else if range.len() >= 2
                && let IrOp::Bytecode(Instruction::Call(argc_u16)) = ops[range.end - 1].op
            {
                split_balanced_arg_slices(
                    ops,
                    (range.start + 1)..(range.end - 1),
                    usize::from(argc_u16),
                )
                .map(|arg_slices| (None, arg_slices))
            } else {
                None
            }
        };

        if let Some((recv_prop_opt, arg_slices)) = call_parsed {
            let slot_bv_opt = if let Some((recv_range, pname)) = recv_prop_opt {
                if let Some(BoundValue::PropsObject(pmap)) = self
                    .a
                    .resolve_bound_value_of_slice(mod_id, owner_fn, recv_range, env)
                {
                    pmap.get(&pname).cloned()
                } else {
                    None
                }
            } else {
                self.a.resolve_bound_value_of_slice(
                    mod_id,
                    owner_fn,
                    range.start..(range.start + 1),
                    env,
                )
            };

            if let Some(BoundValue::SlotTemplate(pl)) = slot_bv_opt {
                let mut call_bvs = Vec::with_capacity(arg_slices.len());
                for ar in arg_slices {
                    let bv = self
                        .a
                        .resolve_bound_value_of_slice(mod_id, owner_fn, ar.clone(), env)
                        .unwrap_or_else(|| BoundValue::CallerExpr {
                            mod_id,
                            fn_id: owner_fn,
                            range: ar,
                            env: Rc::new(env.clone()),
                        });
                    call_bvs.push(bv);
                }
                let res = self.plan_slot_payload_inline(unit, &pl, &call_bvs, parent, anchor)?;
                return Ok(Some(res));
            }
        }

        Ok(None)
    }

    fn record_planned_binding(
        &self,
        unit: &mut UnitPlanBuilder,
        node_slot: usize,
        kind: PlannedBindingKind,
        before_reads: &BTreeSet<ModelPath>,
        before_nums: usize,
        before_vals: usize,
    ) {
        let delta_reads: BTreeSet<ModelPath> = unit
            .read_paths_d0
            .difference(before_reads)
            .cloned()
            .collect();
        let dirty_mask = self
            .dirty
            .domains
            .first()
            .map(|d| d.read_mask_for(&delta_reads))
            .unwrap_or_default();
        unit.plan_bindings.push(PlannedBinding {
            node_slot,
            kind,
            expr_ops: None,
            num_slots: (before_nums..unit.num_slots).collect(),
            val_slots: (before_vals..unit.val_slots).collect(),
            read_paths_d0: delta_reads,
            dirty_mask,
        });
    }

    fn plan_host_element(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_id: usize,
        node: &FrontEndJsxNode,
        kind: IntrinsicKind,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<usize, String> {
        let host_type = kind.host_node_type().unwrap_or(0);
        let node_slot = unit.alloc_node_slot();
        let inner_node_slot = if matches!(
            kind,
            IntrinsicKind::ElemTextInput | IntrinsicKind::ElemScroll
        ) {
            Some(unit.alloc_node_slot())
        } else {
            None
        };

        let compiled_class = self.styles.node_classes.get(&(mod_id, node_id)).cloned();
        let static_style_id = match &compiled_class {
            Some(CompiledClassAttr::Static(sid)) => Some(*sid),
            None => Some(STYLE_ID_NONE),
            _ => None,
        };

        unit.plan_nodes.push(PlannedNode {
            slot: node_slot,
            host_type,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            is_portal_root: false,
            static_style_id,
        });
        if let Some(in_slot) = inner_node_slot {
            let inner_type = if kind == IntrinsicKind::ElemTextInput {
                1
            } else {
                0
            };
            unit.plan_nodes.push(PlannedNode {
                slot: in_slot,
                host_type: inner_type,
                parent: PlannedParent::NodeSlot(node_slot),
                anchor: PlannedAnchor::Zero,
                is_portal_root: false,
                static_style_id: Some(STYLE_ID_NONE),
            });
        }
        unit.ops.push(PlannedOp::HostCreate {
            node_slot,
            inner_node_slot,
            kind,
            host_type,
            static_style_id,
            parent,
            anchor,
        });

        // Dynamic `class`
        let mut node_style_info =
            NodeStyleBindingInfo::Static(static_style_id.unwrap_or(STYLE_ID_NONE));
        if static_style_id.is_none()
            && let Some(c_attr) = compiled_class
        {
            let before_reads = unit.read_paths_d0.clone();
            let before_nums = unit.num_slots;
            let before_vals = unit.val_slots;
            let style_num_slot = unit.alloc_num_slot();
            node_style_info = match &c_attr {
                CompiledClassAttr::Static(sid) => NodeStyleBindingInfo::Static(*sid),
                CompiledClassAttr::Cartesian {
                    combo_style_ids, ..
                } => NodeStyleBindingInfo::Cartesian {
                    style_num_slot,
                    combo_style_ids: combo_style_ids.clone(),
                },
                CompiledClassAttr::DynamicExpr { .. } => {
                    NodeStyleBindingInfo::DynamicExpr { style_num_slot }
                }
            };
            self.analyze_dynamic_class_reads(unit, mod_id, &c_attr, env);
            unit.ops.push(PlannedOp::DynamicClass {
                node_slot,
                style_num_slot,
                mod_id,
                compiled_class: c_attr,
                env: env.clone(),
            });
            self.record_planned_binding(
                unit,
                node_slot,
                PlannedBindingKind::DynamicClass,
                &before_reads,
                before_nums,
                before_vals,
            );
        }

        // Attributes
        let mut event_attrs: Vec<(i32, FrontEndJsxAttrValue)> = Vec::new();
        let mut focusable_attr: Option<FrontEndJsxAttrValue> = None;
        let mut text_input_value: Option<FrontEndJsxAttrValue> = None;
        let mut text_input_placeholder: Option<FrontEndJsxAttrValue> = None;
        let mut text_input_password = false;
        let mut text_input_disabled = false;
        let mut scroll_dir_horiz = false;
        let mut scroll_content_h: Option<FrontEndJsxAttrValue> = None;
        let mut scroll_viewport_h: Option<FrontEndJsxAttrValue> = None;
        let mut scroll_init_off: Option<FrontEndJsxAttrValue> = None;

        for attr in &node.attributes {
            let FrontEndJsxAttr::Named { name, value, .. } = attr else {
                continue;
            };
            if let Some(ev_mask) = event_attr_mask(name) {
                event_attrs.push((ev_mask, value.clone()));
                continue;
            }
            match name.as_str() {
                "class" | "key" => {}
                "style" => {
                    let before_reads = unit.read_paths_d0.clone();
                    let before_nums = unit.num_slots;
                    let before_vals = unit.val_slots;
                    self.plan_style_object_attr(
                        unit,
                        mod_id,
                        owner_fn,
                        node_slot,
                        &node_style_info,
                        value,
                        env,
                    )?;
                    if unit.num_slots > before_nums
                        || unit.val_slots > before_vals
                        || unit.read_paths_d0.len() > before_reads.len()
                    {
                        self.record_planned_binding(
                            unit,
                            node_slot,
                            PlannedBindingKind::StyleObject,
                            &before_reads,
                            before_nums,
                            before_vals,
                        );
                    }
                }
                "debugName" => {
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, value, env);
                    unit.ops.push(PlannedOp::DebugName {
                        node_slot,
                        mod_id,
                        owner_fn,
                        value: value.clone(),
                        env: env.clone(),
                    });
                }
                "focusable" => {
                    focusable_attr = Some(value.clone());
                }
                "hitRect" => {
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, value, env);
                    unit.ops.push(PlannedOp::HitRect {
                        node_slot,
                        mod_id,
                        owner_fn,
                        value: value.clone(),
                        env: env.clone(),
                    });
                }
                "src" if matches!(kind, IntrinsicKind::ElemImage | IntrinsicKind::ElemSprite) => {
                    let before_reads = unit.read_paths_d0.clone();
                    let before_nums = unit.num_slots;
                    let before_vals = unit.val_slots;
                    let tex_slot = unit.alloc_num_slot();
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, value, env);
                    unit.ops.push(PlannedOp::ImageSrc {
                        node_slot,
                        tex_slot,
                        mod_id,
                        owner_fn,
                        value: value.clone(),
                        env: env.clone(),
                    });
                    if unit.num_slots > before_nums
                        || unit.val_slots > before_vals
                        || unit.read_paths_d0.len() > before_reads.len()
                    {
                        self.record_planned_binding(
                            unit,
                            node_slot,
                            PlannedBindingKind::ImageSrc,
                            &before_reads,
                            before_nums,
                            before_vals,
                        );
                    }
                }
                "width"
                    if matches!(
                        kind,
                        IntrinsicKind::ElemImage
                            | IntrinsicKind::ElemSprite
                            | IntrinsicKind::ElemSurface
                    ) =>
                {
                    let before_reads = unit.read_paths_d0.clone();
                    let before_nums = unit.num_slots;
                    let before_vals = unit.val_slots;
                    let slot = unit.alloc_num_slot();
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, value, env);
                    unit.ops.push(PlannedOp::NumericProp {
                        node_slot,
                        prop_id: 1,
                        num_slot: slot,
                        mod_id,
                        owner_fn,
                        value: value.clone(),
                        env: env.clone(),
                    });
                    self.record_planned_binding(
                        unit,
                        node_slot,
                        PlannedBindingKind::StyleProp(1),
                        &before_reads,
                        before_nums,
                        before_vals,
                    );
                }
                "height"
                    if matches!(
                        kind,
                        IntrinsicKind::ElemImage
                            | IntrinsicKind::ElemSprite
                            | IntrinsicKind::ElemSurface
                    ) =>
                {
                    let before_reads = unit.read_paths_d0.clone();
                    let before_nums = unit.num_slots;
                    let before_vals = unit.val_slots;
                    let slot = unit.alloc_num_slot();
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, value, env);
                    unit.ops.push(PlannedOp::NumericProp {
                        node_slot,
                        prop_id: 2,
                        num_slot: slot,
                        mod_id,
                        owner_fn,
                        value: value.clone(),
                        env: env.clone(),
                    });
                    self.record_planned_binding(
                        unit,
                        node_slot,
                        PlannedBindingKind::StyleProp(2),
                        &before_reads,
                        before_nums,
                        before_vals,
                    );
                }
                "value" if kind == IntrinsicKind::ElemTextInput => {
                    text_input_value = Some(value.clone());
                }
                "placeholder" if kind == IntrinsicKind::ElemTextInput => {
                    text_input_placeholder = Some(value.clone());
                }
                "password" if kind == IntrinsicKind::ElemTextInput => {
                    text_input_password = matches!(value, FrontEndJsxAttrValue::BoolShorthand);
                }
                "disabled" => {
                    text_input_disabled = self
                        .a
                        .attr_is_statically_truthy(mod_id, owner_fn, value, env);
                }
                "direction" if kind == IntrinsicKind::ElemScroll => {
                    if let FrontEndJsxAttrValue::String { value: s, .. } = value {
                        scroll_dir_horiz = s == "horizontal";
                    }
                }
                "contentHeight" | "contentWidth" if kind == IntrinsicKind::ElemScroll => {
                    scroll_content_h = Some(value.clone());
                }
                "viewportHeight" | "viewportWidth" if kind == IntrinsicKind::ElemScroll => {
                    scroll_viewport_h = Some(value.clone());
                }
                "initialOffset" if kind == IntrinsicKind::ElemScroll => {
                    scroll_init_off = Some(value.clone());
                }
                _ => {}
            }
        }

        // Focusable
        let force_focusable = kind == IntrinsicKind::ElemTextInput && !text_input_disabled;
        if force_focusable || focusable_attr.is_some() {
            if let Some(fa) = &focusable_attr {
                self.analyze_attr_value_reads(unit, mod_id, owner_fn, fa, env);
            }
            unit.ops.push(PlannedOp::Focusable {
                node_slot,
                mod_id,
                owner_fn,
                attr: focusable_attr,
                force: force_focusable,
                env: env.clone(),
            });
        }

        // Hoisted events
        if !event_attrs.is_empty() && !text_input_disabled {
            self.plan_hoisted_node_events(unit, mod_id, owner_fn, node_slot, &event_attrs, env)?;
        }

        // Element content / children
        match kind {
            IntrinsicKind::ElemText => {
                let before_reads = unit.read_paths_d0.clone();
                let before_nums = unit.num_slots;
                let before_vals = unit.val_slots;
                self.plan_text_element_content(
                    unit,
                    mod_id,
                    owner_fn,
                    node_slot,
                    &node.children,
                    env,
                );
                if unit.num_slots > before_nums
                    || unit.val_slots > before_vals
                    || unit.read_paths_d0.len() > before_reads.len()
                {
                    self.record_planned_binding(
                        unit,
                        node_slot,
                        PlannedBindingKind::Text,
                        &before_reads,
                        before_nums,
                        before_vals,
                    );
                }
            }
            IntrinsicKind::ElemTextInput => {
                let in_slot = inner_node_slot.expect("TextInput inner node");
                let disp_val_slot = unit.alloc_val_slot();
                let raw_val_slot = unit.alloc_val_slot();
                if let Some(va) = &text_input_value {
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, va, env);
                }
                if let Some(pa) = &text_input_placeholder {
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, pa, env);
                }
                unit.ops.push(PlannedOp::TextInputWiring {
                    node_slot,
                    inner_text_slot: in_slot,
                    disp_val_slot,
                    raw_val_slot,
                    mod_id,
                    owner_fn,
                    value_attr: text_input_value,
                    placeholder_attr: text_input_placeholder,
                    is_password: text_input_password,
                    is_disabled: text_input_disabled,
                    env: env.clone(),
                });
                unit.plan_registrations
                    .push(PlannedRegistration::TextInput { node_slot });
            }
            IntrinsicKind::ElemScroll => {
                let in_slot = inner_node_slot.expect("Scroll inner node");
                if let Some(ch) = &scroll_content_h {
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, ch, env);
                }
                if let Some(vh) = &scroll_viewport_h {
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, vh, env);
                }
                if let Some(io) = &scroll_init_off {
                    self.analyze_attr_value_reads(unit, mod_id, owner_fn, io, env);
                }
                unit.ops.push(PlannedOp::ScrollWiring {
                    node_slot,
                    inner_content_slot: in_slot,
                    mod_id,
                    owner_fn,
                    horizontal: scroll_dir_horiz,
                    content_h: scroll_content_h,
                    viewport_h: scroll_viewport_h,
                    init_off: scroll_init_off,
                    env: env.clone(),
                });
                unit.plan_registrations
                    .push(PlannedRegistration::Scroll { node_slot });
                let child_roots = self.plan_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    ParentTarget::NodeSlot(in_slot),
                    AnchorTarget::Zero,
                )?;
                self.plan_link_sibling_anchors(unit, &child_roots, AnchorTarget::Zero);
            }
            _ => {
                let child_roots = self.plan_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    ParentTarget::NodeSlot(node_slot),
                    AnchorTarget::Zero,
                )?;
                self.plan_link_sibling_anchors(unit, &child_roots, AnchorTarget::Zero);
            }
        }

        Ok(node_slot)
    }

    fn resolve_style_prop_patch_mode(
        &self,
        node_style_info: &NodeStyleBindingInfo,
        prop_id: i32,
    ) -> StylePropPatchMode {
        if crate::engine::compiler::ui::style::prop_anim_bit(prop_id).is_none()
            || !self.styles.has_active_transitions()
        {
            return StylePropPatchMode::Snap;
        }
        match node_style_info {
            NodeStyleBindingInfo::Static(sid) => match self.styles.transition_for(*sid, prop_id) {
                Some((dur_ms, easing, delay_ms)) => StylePropPatchMode::Animate {
                    dur_ms,
                    easing,
                    delay_ms,
                },
                None => StylePropPatchMode::Snap,
            },
            NodeStyleBindingInfo::Cartesian {
                style_num_slot,
                combo_style_ids,
            } => {
                if combo_style_ids.is_empty() {
                    return StylePropPatchMode::Snap;
                }
                let first = self.styles.transition_for(combo_style_ids[0], prop_id);
                let uniform = combo_style_ids[1..]
                    .iter()
                    .all(|&sid| self.styles.transition_for(sid, prop_id) == first);
                if uniform {
                    match first {
                        Some((dur_ms, easing, delay_ms)) => StylePropPatchMode::Animate {
                            dur_ms,
                            easing,
                            delay_ms,
                        },
                        None => StylePropPatchMode::Snap,
                    }
                } else {
                    StylePropPatchMode::DynamicStyle {
                        style_num_slot: *style_num_slot,
                    }
                }
            }
            NodeStyleBindingInfo::DynamicExpr { style_num_slot } => {
                StylePropPatchMode::DynamicStyle {
                    style_num_slot: *style_num_slot,
                }
            }
        }
    }

    fn plan_style_object_attr(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        node_style_info: &NodeStyleBindingInfo,
        val: &FrontEndJsxAttrValue,
        env: &ViewEnv,
    ) -> Result<(), String> {
        let FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(eid),
            ..
        } = val
        else {
            return Ok(());
        };
        let Some(raw) = self.a.prog.modules[mod_id]
            .tree
            .ui_meta
            .locate_jsx_expr_ops(
                &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                *eid,
            )
        else {
            return Ok(());
        };
        let mut r = self.a.trim_ir_range(mod_id, owner_fn, raw);
        let mut eff_mod = mod_id;
        let mut eff_fn = owner_fn;
        let mut eff_env = env.clone();

        for _ in 0..8 {
            let Some(bv) =
                self.a
                    .resolve_bound_value_of_slice(eff_mod, eff_fn, r.clone(), &eff_env)
            else {
                break;
            };
            match bv {
                BoundValue::ConstUndefined => return Ok(()),
                BoundValue::CallerExpr {
                    mod_id: cm,
                    fn_id: cf,
                    range: cr,
                    env: cenv,
                } => {
                    eff_mod = cm;
                    eff_fn = cf;
                    r = self.a.trim_ir_range(cm, cf, cr);
                    eff_env = (*cenv).clone();
                }
                _ => break,
            }
        }

        let fields = {
            let func = &self.a.prog.modules[eff_mod].tree.functions[eff_fn];
            let ops = &func.ops;
            if r.is_empty() || !matches!(ops[r.start].op, IrOp::Bytecode(Instruction::Object)) {
                Vec::new()
            } else {
                let mut out = Vec::new();
                let mut p = r.start + 1;
                while p < r.end {
                    let Some(ve) = find_n_values_end_until(ops, p, r.end, 1, |ve| {
                        ve < r.end
                            && matches!(ops[ve].op, IrOp::Bytecode(Instruction::DefineField(_)))
                    }) else {
                        out.clear();
                        break;
                    };
                    if let IrOp::Bytecode(Instruction::DefineField(kc)) = ops[ve].op
                        && let Some(kname) = ir_const_string(func, kc)
                    {
                        out.push((kname, p..ve));
                        p = ve + 1;
                    } else {
                        out.clear();
                        break;
                    }
                }
                out
            }
        };

        let mut planned_fields = Vec::with_capacity(fields.len());
        for (prop_name, val_range) in fields {
            let Some(prop_id) = host_style_prop_id(&prop_name) else {
                return Err(format!(
                    "PUI504: unknown PocketJS style property `{prop_name}`"
                ));
            };
            let num_slot = unit.alloc_num_slot();
            self.analyze_expr_reads_and_locals(
                unit,
                eff_mod,
                eff_fn,
                val_range.clone(),
                &mut eff_env,
                0,
            );
            let patch_mode = self.resolve_style_prop_patch_mode(node_style_info, prop_id);
            planned_fields.push((prop_id, num_slot, val_range, patch_mode));
        }

        if !planned_fields.is_empty() {
            unit.ops.push(PlannedOp::StyleObject {
                node_slot,
                eff_mod,
                eff_fn,
                fields: planned_fields,
                env: eff_env,
            });
        }
        Ok(())
    }

    fn plan_text_element_content(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        children: &[FrontEndJsxChild],
        env: &mut ViewEnv,
    ) {
        let mut flat_children = Vec::with_capacity(children.len());
        self.a
            .flatten_text_children(mod_id, children, &mut flat_children);
        if flat_children.is_empty() {
            return;
        }
        let mut all_static = true;
        let mut static_buf = String::new();
        for ch in &flat_children {
            match ch {
                FrontEndJsxChild::Text { value, .. } => static_buf.push_str(value),
                _ => {
                    all_static = false;
                    break;
                }
            }
        }
        if all_static {
            if !static_buf.is_empty() {
                unit.ops.push(PlannedOp::TextStatic {
                    node_slot,
                    text: static_buf,
                });
            }
            return;
        }

        if self.host_encoding == HostEncoding::Direct
            && let Some(chunks) =
                self.a
                    .try_decompose_direct_text_chunks(mod_id, owner_fn, &flat_children)
        {
            let mut dyn_val_slots = Vec::new();
            for ch in &chunks {
                match ch {
                    DirectTextChunk::Static(_) => {}
                    DirectTextChunk::Expr(r) | DirectTextChunk::StrExpr(r) => {
                        dyn_val_slots.push(unit.alloc_val_slot());
                        self.analyze_expr_reads_and_locals(
                            unit,
                            mod_id,
                            owner_fn,
                            r.clone(),
                            env,
                            0,
                        );
                    }
                    DirectTextChunk::Cond {
                        cond,
                        then_parts,
                        else_parts,
                    } => {
                        let k = then_parts.len().max(else_parts.len()).max(1);
                        for _ in 0..k {
                            dyn_val_slots.push(unit.alloc_val_slot());
                        }
                        self.analyze_expr_reads_and_locals(
                            unit,
                            mod_id,
                            owner_fn,
                            cond.clone(),
                            env,
                            0,
                        );
                        for p in then_parts.iter().chain(else_parts.iter()) {
                            if let DirectTextChunk::Expr(r) | DirectTextChunk::StrExpr(r) = p {
                                self.analyze_expr_reads_and_locals(
                                    unit,
                                    mod_id,
                                    owner_fn,
                                    r.clone(),
                                    env,
                                    0,
                                );
                            }
                        }
                    }
                }
            }
            unit.ops.push(PlannedOp::TextDirectE3 {
                node_slot,
                mod_id,
                owner_fn,
                chunks,
                dyn_val_slots,
                env: env.clone(),
            });
            return;
        }

        let txt_val_slot = unit.alloc_val_slot();
        for ch in &flat_children {
            if let FrontEndJsxChild::Expr {
                mark_expr_id: Some(eid),
                ..
            } = ch
                && let Some(raw) = self.a.prog.modules[mod_id]
                    .tree
                    .ui_meta
                    .locate_jsx_expr_ops(
                        &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                        *eid,
                    )
            {
                let r = self.a.trim_ir_range(mod_id, owner_fn, raw);
                self.analyze_expr_reads_and_locals(unit, mod_id, owner_fn, r, env, 0);
            }
        }
        unit.ops.push(PlannedOp::TextDynamic {
            node_slot,
            txt_val_slot,
            mod_id,
            owner_fn,
            children: flat_children,
            env: env.clone(),
        });
    }

    fn plan_show_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node: &FrontEndJsxNode,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let mut when_attr = None;
        let mut fallback_attr = None;
        let mut keep_alive = false;
        for attr in &node.attributes {
            if let FrontEndJsxAttr::Named { name, value, .. } = attr {
                match name.as_str() {
                    "when" => when_attr = Some(value.clone()),
                    "fallback" => fallback_attr = Some(value.clone()),
                    "keepAlive" => {
                        keep_alive = self
                            .a
                            .attr_is_statically_truthy(mod_id, owner_fn, value, env);
                    }
                    _ => {}
                }
            }
        }
        let Some(FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(when_eid),
            ..
        }) = when_attr
        else {
            return Ok(Vec::new());
        };
        let Some(when_range) = self.a.prog.modules[mod_id]
            .tree
            .ui_meta
            .locate_jsx_expr_ops(
                &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                when_eid,
            )
        else {
            return Ok(Vec::new());
        };
        let when_trimmed = self.a.trim_ir_range(mod_id, owner_fn, when_range);

        let then_payload =
            self.a
                .extract_children_slot_payload(mod_id, owner_fn, &node.children, env);
        let else_payload = fallback_attr
            .as_ref()
            .and_then(|fa| self.a.extract_attr_slot_payload(mod_id, owner_fn, fa, env));

        let then_extra_bindings = match &then_payload {
            Some(SlotPayload::RenderArrow {
                mod_id: am,
                arrow_fn_id: af,
                ..
            }) if !self.a.prog.modules[*am].tree.functions[*af]
                .parameters
                .is_empty() =>
            {
                let when_bv = self
                    .a
                    .resolve_bound_value_of_slice(mod_id, owner_fn, when_trimmed.clone(), env)
                    .unwrap_or_else(|| BoundValue::CallerExpr {
                        mod_id,
                        fn_id: owner_fn,
                        range: when_trimmed.clone(),
                        env: Rc::new(env.clone()),
                    });
                vec![(0u16, when_bv)]
            }
            _ => Vec::new(),
        };

        if let Some(const_b) =
            self.a
                .try_eval_static_bool(mod_id, owner_fn, when_trimmed.clone(), env)
        {
            if const_b {
                if let Some(pl) = then_payload {
                    let call_args: Vec<BoundValue> =
                        then_extra_bindings.into_iter().map(|(_, bv)| bv).collect();
                    return self.plan_slot_payload_inline(unit, &pl, &call_args, parent, anchor);
                }
            } else if let Some(pl) = else_payload {
                return self.plan_slot_payload_inline(unit, &pl, &[], parent, anchor);
            }
            return Ok(Vec::new());
        }

        self.plan_inline_conditional_region(
            unit,
            mod_id,
            owner_fn,
            when_trimmed,
            then_payload,
            then_extra_bindings,
            else_payload,
            keep_alive,
            node.span,
            env,
            parent,
            anchor,
        )
    }

    fn plan_inline_conditional_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        cond_range: Range<usize>,
        then_payload: Option<SlotPayload>,
        then_extra_bindings: Vec<(u16, BoundValue)>,
        else_payload: Option<SlotPayload>,
        keep_alive: bool,
        span: Span,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        if else_payload.is_none() && then_payload.is_none() {
            return Ok(Vec::new());
        }
        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let else_uid = if let Some(ep) = else_payload {
            Some(self.plan_jsx_payload_unit(
                "show_else",
                &ep,
                &parent_ctx_hints,
                &[],
                span,
                &mut unit.read_paths_d0,
            )?)
        } else {
            None
        };
        let then_uid = if let Some(tp) = then_payload {
            Some(self.plan_jsx_payload_unit(
                "show_then",
                &tp,
                &parent_ctx_hints,
                &then_extra_bindings,
                span,
                &mut unit.read_paths_d0,
            )?)
        } else {
            None
        };

        let region_slot = unit.alloc_num_slot();
        self.analyze_expr_reads_and_locals(unit, mod_id, owner_fn, cond_range.clone(), env, 0);

        unit.ops.push(PlannedOp::InlineCondRegion {
            region_slot,
            mod_id,
            owner_fn,
            cond_range,
            else_unit_id: else_uid,
            then_unit_id: then_uid,
            keep_alive,
            parent,
            anchor,
            env: env.clone(),
        });
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::InlineCond,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![else_uid, then_uid],
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn plan_inline_multi_branch_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        arms: Vec<(Range<usize>, Option<SlotPayload>)>,
        else_payload: Option<SlotPayload>,
        keep_alive: bool,
        span: Span,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let mut branch_unit_ids: Vec<Option<usize>> =
            Vec::with_capacity(arms.len() + usize::from(else_payload.is_some()));
        let mut arm_conds = Vec::with_capacity(arms.len());
        for (idx, (cond_range, pl_opt)) in arms.into_iter().enumerate() {
            if let Some(pl) = pl_opt {
                let b_id = branch_unit_ids.len() as i32;
                let uid = self.plan_jsx_payload_unit(
                    &format!("tern_{idx}"),
                    &pl,
                    &parent_ctx_hints,
                    &[],
                    span,
                    &mut unit.read_paths_d0,
                )?;
                branch_unit_ids.push(Some(uid));
                arm_conds.push((cond_range, b_id));
            } else {
                branch_unit_ids.push(None);
                arm_conds.push((cond_range, -1));
            }
        }
        let fb_idx = if let Some(ep) = else_payload {
            let idx = branch_unit_ids.len() as i32;
            let uid = self.plan_jsx_payload_unit(
                "tern_else",
                &ep,
                &parent_ctx_hints,
                &[],
                span,
                &mut unit.read_paths_d0,
            )?;
            branch_unit_ids.push(Some(uid));
            idx
        } else {
            -1
        };

        let region_slot = unit.alloc_num_slot();
        for (cond_range, _) in &arm_conds {
            self.analyze_expr_reads_and_locals(unit, mod_id, owner_fn, cond_range.clone(), env, 0);
        }

        unit.ops.push(PlannedOp::InlineMultiBranchRegion {
            region_slot,
            mod_id,
            owner_fn,
            arm_conds,
            fb_idx,
            branch_unit_ids: branch_unit_ids.clone(),
            keep_alive,
            parent,
            anchor,
            env: env.clone(),
        });
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::InlineMultiBranch,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: branch_unit_ids,
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn plan_defer_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node: &FrontEndJsxNode,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let mut frames_attr = None;
        let mut fallback_attr = None;
        for attr in &node.attributes {
            if let FrontEndJsxAttr::Named { name, value, .. } = attr {
                match name.as_str() {
                    "delayFrames" | "frames" => frames_attr = Some(value.clone()),
                    "fallback" => fallback_attr = Some(value.clone()),
                    _ => {}
                }
            }
        }
        let then_payload =
            self.a
                .extract_children_slot_payload(mod_id, owner_fn, &node.children, env);
        let else_payload = fallback_attr
            .as_ref()
            .and_then(|fa| self.a.extract_attr_slot_payload(mod_id, owner_fn, fa, env));
        if else_payload.is_none() && then_payload.is_none() {
            return Ok(Vec::new());
        }

        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let else_uid = if let Some(ep) = else_payload {
            Some(self.plan_jsx_payload_unit(
                "defer_fb",
                &ep,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?)
        } else {
            None
        };
        let then_uid = if let Some(tp) = then_payload {
            Some(self.plan_jsx_payload_unit(
                "defer_body",
                &tp,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?)
        } else {
            None
        };

        let loc_slot = unit.alloc_loc_num_slot();
        let region_slot = unit.alloc_num_slot();
        if let Some(fv) = &frames_attr {
            self.analyze_attr_value_reads(unit, mod_id, owner_fn, fv, env);
        }

        unit.ops.push(PlannedOp::DeferRegion {
            loc_slot,
            region_slot,
            mod_id,
            owner_fn,
            frames_attr,
            else_unit_id: else_uid,
            then_unit_id: then_uid,
            parent,
            anchor,
            env: env.clone(),
        });
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::Defer,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![else_uid, then_uid],
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn plan_switch_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node: &FrontEndJsxNode,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let mut fallback_attr = None;
        let mut keep_alive = false;
        for attr in &node.attributes {
            if let FrontEndJsxAttr::Named { name, value, .. } = attr {
                if name == "fallback" {
                    fallback_attr = Some(value.clone());
                } else if name == "keepAlive" {
                    keep_alive = self
                        .a
                        .attr_is_statically_truthy(mod_id, owner_fn, value, env);
                }
            }
        }

        type MatchArmSpec = (Range<usize>, Option<SlotPayload>, Vec<(u16, BoundValue)>);
        let mut match_arms: Vec<MatchArmSpec> = Vec::new();
        for ch in &node.children {
            let FrontEndJsxChild::Element(mid) = ch else {
                continue;
            };
            let mnode = self.a.prog.modules[mod_id].tree.jsx_views[*mid].clone();
            let Some(mtag) = mnode.tag.as_deref() else {
                continue;
            };
            if self.a.resolve_jsx_tag_symbol(mod_id, mtag)
                != Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionMatch))
            {
                continue;
            }
            let mut m_when = None;
            for ma in &mnode.attributes {
                if let FrontEndJsxAttr::Named { name, value, .. } = ma {
                    if name == "when" {
                        m_when = Some(value.clone());
                    } else if name == "keepAlive"
                        && self
                            .a
                            .attr_is_statically_truthy(mod_id, owner_fn, value, env)
                    {
                        keep_alive = true;
                    }
                }
            }
            let Some(FrontEndJsxAttrValue::Expr {
                mark_expr_id: Some(weid),
                ..
            }) = m_when
            else {
                continue;
            };
            let Some(wr) = self.a.prog.modules[mod_id]
                .tree
                .ui_meta
                .locate_jsx_expr_ops(
                    &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                    weid,
                )
            else {
                continue;
            };
            let w_trim = self.a.trim_ir_range(mod_id, owner_fn, wr);
            let mpl = self
                .a
                .extract_children_slot_payload(mod_id, owner_fn, &mnode.children, env);
            let extra = match &mpl {
                Some(SlotPayload::RenderArrow {
                    mod_id: am,
                    arrow_fn_id: af,
                    ..
                }) if !self.a.prog.modules[*am].tree.functions[*af]
                    .parameters
                    .is_empty() =>
                {
                    let wbv = self
                        .a
                        .resolve_bound_value_of_slice(mod_id, owner_fn, w_trim.clone(), env)
                        .unwrap_or_else(|| BoundValue::CallerExpr {
                            mod_id,
                            fn_id: owner_fn,
                            range: w_trim.clone(),
                            env: Rc::new(env.clone()),
                        });
                    vec![(0u16, wbv)]
                }
                _ => Vec::new(),
            };
            match_arms.push((w_trim, mpl, extra));
        }

        let fb_payload = fallback_attr
            .as_ref()
            .and_then(|fa| self.a.extract_attr_slot_payload(mod_id, owner_fn, fa, env));
        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let mut branch_unit_ids: Vec<Option<usize>> =
            Vec::with_capacity(match_arms.len() + usize::from(fb_payload.is_some()));
        let mut match_conds = Vec::with_capacity(match_arms.len());
        for (idx, (w_range, pl_opt, extra)) in match_arms.into_iter().enumerate() {
            if let Some(pl) = pl_opt {
                let uid = self.plan_jsx_payload_unit(
                    &format!("match_{idx}"),
                    &pl,
                    &parent_ctx_hints,
                    &extra,
                    node.span,
                    &mut unit.read_paths_d0,
                )?;
                branch_unit_ids.push(Some(uid));
            } else {
                branch_unit_ids.push(None);
            }
            match_conds.push(w_range);
        }
        let fb_idx = if let Some(fbp) = fb_payload {
            let idx = branch_unit_ids.len() as i32;
            let uid = self.plan_jsx_payload_unit(
                "switch_fb",
                &fbp,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?;
            branch_unit_ids.push(Some(uid));
            idx
        } else {
            -1
        };

        let region_slot = unit.alloc_num_slot();
        for w_range in &match_conds {
            self.analyze_expr_reads_and_locals(unit, mod_id, owner_fn, w_range.clone(), env, 0);
        }

        unit.ops.push(PlannedOp::SwitchRegion {
            region_slot,
            mod_id,
            owner_fn,
            match_conds,
            fb_idx,
            branch_unit_ids: branch_unit_ids.clone(),
            keep_alive,
            parent,
            anchor,
            env: env.clone(),
        });
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::Switch,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: branch_unit_ids,
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn plan_for_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node: &FrontEndJsxNode,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let mut each_attr = None;
        let mut key_attr = None;
        let mut where_attr = None;
        let mut fallback_attr = None;
        for attr in &node.attributes {
            if let FrontEndJsxAttr::Named { name, value, .. } = attr {
                match name.as_str() {
                    "each" => each_attr = Some(value.clone()),
                    "key" => key_attr = Some(value.clone()),
                    "where" => where_attr = Some(value.clone()),
                    "fallback" => fallback_attr = Some(value.clone()),
                    _ => {}
                }
            }
        }
        let Some(FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(each_eid),
            ..
        }) = each_attr
        else {
            return Ok(Vec::new());
        };
        let Some(each_raw) = self.a.prog.modules[mod_id]
            .tree
            .ui_meta
            .locate_jsx_expr_ops(
                &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                each_eid,
            )
        else {
            return Ok(Vec::new());
        };
        let mut each_range = self.a.trim_ir_range(mod_id, owner_fn, each_raw);
        let mut select_where_fn: Option<(ModuleId, FunctionId)> = None;
        if let Some((inner_each, sel_where)) =
            self.a
                .try_unwrap_simple_select(mod_id, owner_fn, each_range.clone(), env)
        {
            each_range = inner_each;
            select_where_fn = sel_where;
        }

        let each_bv =
            self.a
                .resolve_bound_value_of_slice(mod_id, owner_fn, each_range.clone(), env);
        let mut linear_arr_chain: Option<Vec<String>> = None;
        let mut is_linear_heap_arr = false;
        let mut elem_ty_opt: Option<ModelType> = None;

        if let Some(BoundValue::ModelPath { steps, ty, .. }) = &each_bv {
            if let Some(ModelType::Array(inner)) = ty {
                elem_ty_opt = Some((**inner).clone());
            }
            if steps.iter().all(|s| matches!(s, ModelAccessStep::Field(_))) {
                let chain: Vec<String> = steps
                    .iter()
                    .filter_map(|s| match s {
                        ModelAccessStep::Field(f) => Some(f.clone()),
                        _ => None,
                    })
                    .collect();
                is_linear_heap_arr = ty.as_ref().is_some_and(ModelType::is_linear_heap);
                unit.read_paths_d0
                    .insert(ModelPath::ArrayStructure(chain.clone()));
                unit.read_paths_d0
                    .insert(ModelPath::ArrayElements(chain.clone()));
                linear_arr_chain = Some(chain);
            }
        }

        let (key_arrow, key_field_info, is_string_key) = self.a.analyze_for_key_attr(
            mod_id,
            owner_fn,
            key_attr.as_ref(),
            elem_ty_opt.as_ref(),
            env,
        );
        let where_arrow = where_attr
            .as_ref()
            .and_then(|wa| self.a.extract_inline_arrow(mod_id, owner_fn, wa))
            .or(select_where_fn);

        let Some(SlotPayload::RenderArrow {
            mod_id: row_mod_id,
            arrow_fn_id: row_fn_id,
            env: row_outer_env,
        }) = self
            .a
            .extract_children_slot_payload(mod_id, owner_fn, &node.children, env)
        else {
            return Ok(Vec::new());
        };
        let row_uses_pos_idx = self.a.prog.modules[row_mod_id].tree.functions[row_fn_id]
            .parameters
            .len()
            >= 2;

        let non_model_source_val_slot = if !matches!(each_bv, Some(BoundValue::ModelPath { .. })) {
            Some(unit.alloc_val_slot())
        } else {
            None
        };

        let parent_ctx = unit.ctx_arg_count;
        let orig_idx_arg = 1 + parent_ctx;
        let pos_idx_arg = 2 + parent_ctx;
        let mut row_ctx_hints = Vec::with_capacity((parent_ctx + 2) as usize);
        for c in 0..parent_ctx {
            row_ctx_hints.push((format!("c{c}"), TsTypeHint::Number));
        }
        row_ctx_hints.push(("origIdx".to_owned(), TsTypeHint::Number));
        row_ctx_hints.push(("posIdx".to_owned(), TsTypeHint::Number));

        let mut row_read_paths_d0 = BTreeSet::new();
        let (row_unit_id, takes_src_arr_arg) = if let Some(BoundValue::ModelPath {
            steps, ..
        }) = &each_bv
        {
            let mut row_steps = steps.clone();
            row_steps.push(ModelAccessStep::ArrayIndexArg {
                arg_idx: orig_idx_arg,
                key_field: key_field_info.clone(),
            });
            let item_bv = BoundValue::ModelPath {
                steps: row_steps,
                ty: elem_ty_opt.clone(),
                key_field: key_field_info.clone(),
            };
            let idx_bv = BoundValue::UnitArg {
                arg_idx: pos_idx_arg,
                is_string: false,
            };
            let pl = SlotPayload::RenderArrow {
                mod_id: row_mod_id,
                arrow_fn_id: row_fn_id,
                env: row_outer_env,
            };
            let uid = self.plan_jsx_payload_unit(
                &format!("for_row_f{row_fn_id}"),
                &pl,
                &row_ctx_hints,
                &[(0, item_bv), (1, idx_bv)],
                node.span,
                &mut row_read_paths_d0,
            )?;
            (uid, false)
        } else {
            let mut ext_hints = Vec::with_capacity((parent_ctx + 3) as usize);
            for c in 0..parent_ctx {
                ext_hints.push((format!("c{c}"), TsTypeHint::Number));
            }
            let src_arg = 1 + parent_ctx;
            let o_arg = 2 + parent_ctx;
            let p_arg = 3 + parent_ctx;
            ext_hints.push(("srcArr".to_owned(), TsTypeHint::Shared));
            ext_hints.push(("origIdx".to_owned(), TsTypeHint::Number));
            ext_hints.push(("posIdx".to_owned(), TsTypeHint::Number));

            let mut row_sub_env =
                self.a
                    .derive_child_closure_env(row_mod_id, row_fn_id, &row_outer_env);
            let mut r_unit = self.open_unit_plan(&format!("for_shrow_f{row_fn_id}"), &ext_hints);
            row_sub_env.args.insert(
                0,
                BoundValue::SharedArrayElem {
                    src_arg,
                    idx_arg: o_arg,
                },
            );
            row_sub_env.args.insert(
                1,
                BoundValue::UnitArg {
                    arg_idx: p_arg,
                    is_string: false,
                },
            );
            let rm_par = r_unit.mount_parent_arg();
            let rm_anc = r_unit.mount_anchor_arg();
            let r_roots = self.plan_function_jsx_body(
                &mut r_unit,
                row_mod_id,
                row_fn_id,
                &mut row_sub_env,
                ParentTarget::UnitArg(rm_par),
                AnchorTarget::UnitArg(rm_anc),
            )?;
            self.plan_link_sibling_anchors(&mut r_unit, &r_roots, AnchorTarget::UnitArg(rm_anc));
            row_read_paths_d0.extend(r_unit.read_paths_d0.iter().cloned());
            let uid = self.finalize_unit_plan(
                r_unit,
                &r_roots,
                row_mod_id,
                node.span,
                None,
                &format!("for_shrow_f{row_fn_id}"),
                false,
            );
            (uid, true)
        };
        unit.read_paths_d0.extend(row_read_paths_d0.iter().cloned());

        let fb_unit_opt = if let Some(fa) = &fallback_attr
            && let Some(fb_pl) = self.a.extract_attr_slot_payload(mod_id, owner_fn, fa, env)
        {
            let fb_slot = unit.alloc_num_slot();
            let parent_ctx_hints = unit.ctx_arg_hints.clone();
            let fb_uid = self.plan_jsx_payload_unit(
                "for_fb",
                &fb_pl,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?;
            Some((fb_slot, fb_uid))
        } else {
            None
        };

        let region_slot = unit.alloc_num_slot();

        // Analyze reads from `each_range`, `where_arrow`, and `key_arrow` on `unit`
        self.analyze_expr_reads_and_locals(unit, mod_id, owner_fn, each_range.clone(), env, 0);
        if let Some((wm, wf)) = where_arrow {
            let mut w_env = self.a.derive_child_closure_env(wm, wf, env);
            self.a.bind_function_param_locals(wm, wf, &mut w_env);
            let w_len = self.a.prog.modules[wm].tree.functions[wf].ops.len();
            self.analyze_expr_reads_and_locals(unit, wm, wf, 0..w_len, &mut w_env, 0);
        }
        if let Some((km, kf)) = key_arrow {
            let mut k_env = self.a.derive_child_closure_env(km, kf, env);
            self.a.bind_function_param_locals(km, kf, &mut k_env);
            let k_len = self.a.prog.modules[km].tree.functions[kf].ops.len();
            self.analyze_expr_reads_and_locals(unit, km, kf, 0..k_len, &mut k_env, 0);
        }

        if let Some((fb_slot, fb_uid)) = fb_unit_opt {
            unit.plan_child_units.push(PlannedChildUnit {
                inst_num_slot: fb_slot,
                root_node_slot: None,
                child_unit_id: fb_uid,
                always_destroy_host: true,
                parent: parent.to_planned(),
                anchor: anchor.to_planned(),
            });
        }
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::For,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![Some(row_unit_id)],
        });
        unit.ops.push(PlannedOp::ForRegion {
            region_slot,
            mod_id,
            owner_fn,
            each_range,
            each_bv,
            linear_arr_chain,
            is_linear_heap_arr,
            key_arrow,
            key_field_info,
            is_string_key,
            where_arrow,
            row_uses_pos_idx,
            non_model_source_val_slot,
            row_unit_id,
            takes_src_arr_arg,
            row_read_paths_d0,
            fb_unit_opt,
            parent,
            anchor,
            env: env.clone(),
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn plan_index_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node: &FrontEndJsxNode,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let mut each_attr = None;
        for attr in &node.attributes {
            if let FrontEndJsxAttr::Named { name, value, .. } = attr
                && (name == "each" || name == "count")
            {
                each_attr = Some((name.clone(), value.clone()));
            }
        }
        let Some((
            attr_name,
            FrontEndJsxAttrValue::Expr {
                mark_expr_id: Some(each_eid),
                ..
            },
        )) = each_attr
        else {
            return Ok(Vec::new());
        };
        let Some(each_raw) = self.a.prog.modules[mod_id]
            .tree
            .ui_meta
            .locate_jsx_expr_ops(
                &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                each_eid,
            )
        else {
            return Ok(Vec::new());
        };
        let each_range = self.a.trim_ir_range(mod_id, owner_fn, each_raw);
        let Some(SlotPayload::RenderArrow {
            mod_id: row_mod_id,
            arrow_fn_id: row_fn_id,
            env: row_outer_env,
        }) = self
            .a
            .extract_children_slot_payload(mod_id, owner_fn, &node.children, env)
        else {
            return Ok(Vec::new());
        };

        let is_count_mode = attr_name == "count";
        let each_bv =
            self.a
                .resolve_bound_value_of_slice(mod_id, owner_fn, each_range.clone(), env);

        let parent_ctx = unit.ctx_arg_count;
        let idx_arg = 1 + parent_ctx;
        let mut row_ctx_hints = Vec::with_capacity((parent_ctx + 1) as usize);
        for c in 0..parent_ctx {
            row_ctx_hints.push((format!("c{c}"), TsTypeHint::Number));
        }
        row_ctx_hints.push(("idx".to_owned(), TsTypeHint::Number));

        let idx_bv = BoundValue::UnitArg {
            arg_idx: idx_arg,
            is_string: false,
        };
        let item_bv = if is_count_mode {
            idx_bv.clone()
        } else if let Some(BoundValue::ModelPath { steps, ty, .. }) = &each_bv {
            let elem_t = match ty {
                Some(ModelType::Array(inner)) => Some((**inner).clone()),
                _ => None,
            };
            let mut rsteps = steps.clone();
            rsteps.push(ModelAccessStep::ArrayIndexArg {
                arg_idx: idx_arg,
                key_field: None,
            });
            BoundValue::ModelPath {
                steps: rsteps,
                ty: elem_t,
                key_field: None,
            }
        } else {
            BoundValue::IndexedCallerExpr {
                mod_id,
                fn_id: owner_fn,
                arr_range: each_range.clone(),
                idx_arg,
                env: Rc::new(env.clone()),
            }
        };

        let pl = SlotPayload::RenderArrow {
            mod_id: row_mod_id,
            arrow_fn_id: row_fn_id,
            env: row_outer_env,
        };
        let idx_row_uid = self.plan_jsx_payload_unit(
            &format!("idx_row_f{row_fn_id}"),
            &pl,
            &row_ctx_hints,
            &[(0, item_bv), (1, idx_bv)],
            node.span,
            &mut unit.read_paths_d0,
        )?;

        let region_slot = unit.alloc_num_slot();
        self.analyze_expr_reads_and_locals(unit, mod_id, owner_fn, each_range.clone(), env, 0);

        unit.ops.push(PlannedOp::IndexRegion {
            region_slot,
            mod_id,
            owner_fn,
            each_range,
            is_count_mode,
            idx_row_unit_id: idx_row_uid,
            parent,
            anchor,
            env: env.clone(),
        });
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::Index,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![Some(idx_row_uid)],
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn plan_focus_region(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node: &FrontEndJsxNode,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let mut scope_attr = None;
        let mut trap = false;
        let mut grid_cols = env.focus_grid_cols;
        for attr in &node.attributes {
            if let FrontEndJsxAttr::Named { name, value, .. } = attr {
                match name.as_str() {
                    "scopeId" => scope_attr = Some(value.clone()),
                    "trap" => {
                        trap = self
                            .a
                            .attr_is_statically_truthy(mod_id, owner_fn, value, env);
                    }
                    "gridCols" => {
                        if let Some(n) = self.a.try_eval_static_num(mod_id, owner_fn, value, env) {
                            grid_cols = (n as i32).max(1);
                        }
                    }
                    _ => {}
                }
            }
        }

        let scope_slot = unit.alloc_num_slot();
        if let Some(sa) = &scope_attr {
            self.analyze_attr_value_reads(unit, mod_id, owner_fn, sa, env);
        }
        if trap {
            unit.plan_registrations
                .push(PlannedRegistration::FocusScope {
                    scope_num_slot: scope_slot,
                });
        }
        unit.ops.push(PlannedOp::FocusScope {
            scope_slot,
            mod_id,
            owner_fn,
            scope_attr,
            trap,
            env: env.clone(),
        });

        let prev_scope = env.focus_scope_arg.clone();
        let prev_cols = env.focus_grid_cols;
        env.focus_scope_arg = Some(BoundValue::FocusScopeLocal {
            owner_unit_id: unit.unit_id,
            scope_slot,
        });
        env.focus_grid_cols = grid_cols;
        let res = self.plan_jsx_children_list(
            unit,
            mod_id,
            owner_fn,
            &node.children,
            env,
            parent,
            anchor,
        )?;
        env.focus_scope_arg = prev_scope;
        env.focus_grid_cols = prev_cols;
        Ok(res)
    }

    fn plan_child_component_call(
        &mut self,
        unit: &mut UnitPlanBuilder,
        caller_mod_id: ModuleId,
        caller_fn_id: FunctionId,
        node: &FrontEndJsxNode,
        comp_id: usize,
        caller_env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let comp = self.a.prog.components[comp_id].clone();
        let mut props_map: BTreeMap<String, BoundValue> = BTreeMap::new();
        for attr in &node.attributes {
            let FrontEndJsxAttr::Named { name, value, .. } = attr else {
                continue;
            };
            let bv = self.a.attr_value_to_bound_value(
                caller_mod_id,
                caller_fn_id,
                name,
                value,
                caller_env,
            );
            props_map.insert(name.clone(), bv);
        }
        if !node.children.is_empty()
            && let Some(ch_pl) = self.a.extract_children_slot_payload(
                caller_mod_id,
                caller_fn_id,
                &node.children,
                caller_env,
            )
        {
            props_map.insert("children".to_owned(), BoundValue::SlotTemplate(ch_pl));
        }

        let mut child_env = ViewEnv {
            scope_id: 0,
            args: BTreeMap::new(),
            locals: BTreeMap::new(),
            closures: BTreeMap::new(),
            focus_scope_arg: caller_env.focus_scope_arg.clone(),
            focus_grid_cols: caller_env.focus_grid_cols,
            in_handler_closure: false,
        };
        let takes_direct_focus = comp_takes_direct_focus_param(self.a.prog, &comp)
            && props_map.len() == 1
            && (props_map.contains_key("model")
                || props_map.contains_key("m")
                || props_map.contains_key("slice"));
        if takes_direct_focus {
            let (_, only_v) = props_map.into_iter().next().expect("len == 1");
            child_env.args.insert(0, only_v);
        } else {
            child_env.args.insert(0, BoundValue::PropsObject(props_map));
        }

        let comp_has_local = self
            .summaries
            .components
            .get(comp_id)
            .is_some_and(|cs| !cs.local_fields.is_empty());

        if !comp_has_local {
            return self.plan_function_jsx_body(
                unit,
                comp.module_id,
                comp.fn_id,
                &mut child_env,
                parent,
                anchor,
            );
        }

        let parent_ctx = unit.ctx_arg_count;
        let mut ctx_hints = Vec::with_capacity(parent_ctx as usize);
        for c in 0..parent_ctx {
            ctx_hints.push((format!("c{c}"), TsTypeHint::Number));
        }
        let child_unit_id = self.plan_component_unit(
            &comp.local_name,
            comp.module_id,
            comp.fn_id,
            comp.span,
            &ctx_hints,
            &mut child_env,
            None,
            Some(&mut unit.read_paths_d0),
            comp.role == crate::engine::compiler::ui::module_graph::ModuleRole::App,
        )?;

        let child_inst_slot = unit.alloc_num_slot();
        let child_node_slot = unit.alloc_node_slot();

        unit.ops.push(PlannedOp::ChildComponent {
            child_unit_id,
            child_inst_slot,
            child_node_slot,
            parent,
            anchor,
        });
        unit.plan_child_units.push(PlannedChildUnit {
            inst_num_slot: child_inst_slot,
            root_node_slot: Some(child_node_slot),
            child_unit_id,
            always_destroy_host: matches!(parent, ParentTarget::OverlayRoot),
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
        });
        Ok(vec![MountRoot::ChildHandleSlot(child_node_slot)])
    }

    // ========================================================================
    // Preamble Planning (`local`, `find`, symbolic aliases, general `const`)
    // ========================================================================

    fn plan_preamble_statements(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let mut skip_ranges: Vec<Range<usize>> = Vec::new();
        let mut cursor = range.start;
        while cursor < range.end {
            if let Some((stmt_end, dst_loc, local_fields)) = self
                .a
                .try_match_local_hook_decl(mod_id, fn_id, cursor, range.end)
            {
                let mut field_map = BTreeMap::new();
                for (fname, val_slice) in local_fields {
                    let kind = self
                        .a
                        .infer_local_init_kind(mod_id, fn_id, val_slice.clone(), env);
                    let field_slot = match kind {
                        0 => LocalFieldSlot::Num {
                            off: unit.alloc_loc_num_slot(),
                            is_bool: false,
                        },
                        1 => LocalFieldSlot::Num {
                            off: unit.alloc_loc_num_slot(),
                            is_bool: true,
                        },
                        2 => LocalFieldSlot::Str {
                            off: unit.alloc_loc_str_slot(),
                        },
                        _ => LocalFieldSlot::Val {
                            off: unit.alloc_val_slot(),
                        },
                    };
                    self.analyze_expr_reads_and_locals(
                        unit,
                        mod_id,
                        fn_id,
                        val_slice.clone(),
                        env,
                        0,
                    );
                    unit.ops.push(PlannedOp::PreambleLocalFieldInit {
                        field_slot: field_slot.clone(),
                        mod_id,
                        fn_id,
                        val_range: val_slice,
                        env: env.clone(),
                    });
                    field_map.insert(fname, field_slot);
                }
                env.locals.insert(
                    dst_loc,
                    BoundValue::LocalRecord {
                        owner_unit_id: unit.unit_id,
                        fields: field_map,
                    },
                );
                skip_ranges.push(cursor..stmt_end);
                cursor = stmt_end;
                continue;
            }
            cursor += 1;
        }

        let mut preamble_arrow_locs: Vec<u16> = Vec::new();
        let mut p = range.start;
        while p < range.end {
            if let Some(sr) = skip_ranges.iter().find(|r| r.start == p) {
                p = sr.end;
                continue;
            }
            let is_noop_head = matches!(
                self.a.prog.modules[mod_id].tree.functions[fn_id].ops[p].op,
                IrOp::UiMark(_)
                    | IrOp::EnterScope(_)
                    | IrOp::LeaveScope(_)
                    | IrOp::Bytecode(Instruction::SetLocalUninitialized(_))
            );
            if is_noop_head {
                p += 1;
                continue;
            }

            if let Some(destr_end) = self
                .a
                .try_apply_preamble_props_destructuring(mod_id, fn_id, p, range.end, env)
            {
                p = destr_end;
                continue;
            }

            if let Some((stmt_end, dst, call_range, arr_range)) = self
                .a
                .try_peek_preamble_linear_find(mod_id, fn_id, p, range.end, env)
            {
                let find_id = self.next_find_id;
                self.next_find_id += 1;
                self.linear_find_keys.insert((unit.unit_id, find_id));
                let before_reads = unit.read_paths_d0.clone();
                let snap_env = env.clone();
                self.analyze_expr_reads_and_locals(unit, mod_id, fn_id, call_range.clone(), env, 0);
                let deps_d0: BTreeSet<ModelPath> = unit
                    .read_paths_d0
                    .difference(&before_reads)
                    .cloned()
                    .collect();
                unit.ops.push(PlannedOp::PreambleLinearFind {
                    find_id,
                    mod_id,
                    fn_id,
                    call_range,
                    env: snap_env.clone(),
                });
                env.locals.insert(
                    dst,
                    BoundValue::FoundLinearElem {
                        mod_id,
                        fn_id,
                        arr_range,
                        env: Rc::new(snap_env),
                        owner_unit_id: unit.unit_id,
                        find_id,
                        deps_d0,
                    },
                );
                p = stmt_end;
                continue;
            }

            if let Some((alias_end, dst_loc, alias_bv)) = self
                .a
                .try_match_symbolic_preamble_alias(mod_id, fn_id, p, range.end, env)
            {
                if matches!(alias_bv, BoundValue::CallbackArrow { .. })
                    && !preamble_arrow_locs.contains(&dst_loc)
                {
                    preamble_arrow_locs.push(dst_loc);
                }
                env.locals.insert(dst_loc, alias_bv);
                p = alias_end;
                continue;
            }

            let seg_end = skip_ranges
                .iter()
                .filter(|r| r.start > p)
                .map(|r| r.start)
                .min()
                .unwrap_or(range.end);
            let mut next_stop = seg_end;
            let mut furthest_jump = p;
            for scan in (p + 1)..seg_end {
                if let IrOp::Bytecode(
                    Instruction::Goto(t)
                    | Instruction::IfFalse(t)
                    | Instruction::IfTrue(t)
                    | Instruction::Catch(t),
                ) = self.a.prog.modules[mod_id].tree.functions[fn_id].ops[scan - 1].op
                {
                    furthest_jump = furthest_jump.max(t as usize);
                }
                if scan < furthest_jump {
                    continue;
                }
                if self
                    .a
                    .try_match_symbolic_preamble_alias(mod_id, fn_id, scan, seg_end, env)
                    .is_some()
                    || self
                        .a
                        .try_peek_preamble_linear_find(mod_id, fn_id, scan, seg_end, env)
                        .is_some()
                    || self
                        .a
                        .try_peek_preamble_props_destructuring_end(
                            mod_id, fn_id, scan, seg_end, env,
                        )
                        .is_some()
                {
                    next_stop = scan;
                    break;
                }
            }
            let env_before = env.clone();
            self.analyze_expr_reads_and_locals(unit, mod_id, fn_id, p..next_stop, env, 0);
            unit.ops.push(PlannedOp::PreambleExpr {
                mod_id,
                fn_id,
                range: p..next_stop,
                env: env_before,
            });
            p = next_stop;
        }

        let preamble_deps = unit.read_paths_d0.clone();
        for bv in env.locals.values_mut() {
            match bv {
                BoundValue::PreambleLocal {
                    owner_unit_id,
                    deps_d0,
                    ..
                }
                | BoundValue::FoundLinearElem {
                    owner_unit_id,
                    deps_d0,
                    ..
                } if *owner_unit_id == unit.unit_id => {
                    deps_d0.extend(preamble_deps.iter().cloned());
                }
                _ => {}
            }
        }
        // Reconcile lexical sibling bindings across preamble arrow closures (`const a = () => b(); const b = () => ...`)
        // using a finite layered DAG (excluding self-reference) so forward-referenced helpers and later `const`s
        // resolve identically to JavaScript lexical scoping without forming `Rc` cycles.
        if !preamble_arrow_locs.is_empty() {
            let passes = preamble_arrow_locs.len().clamp(1, 4);
            for _ in 0..passes {
                let snap_locals = env.locals.clone();
                for &arrow_loc in &preamble_arrow_locs {
                    if let Some(BoundValue::CallbackArrow { env: cb_env, .. }) =
                        env.locals.get_mut(&arrow_loc)
                    {
                        let inner = Rc::make_mut(cb_env);
                        for (&k, v) in &snap_locals {
                            if k != arrow_loc {
                                inner.locals.insert(k, v.clone());
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // ========================================================================
    // Pure Domain-0 Read-Path & Preamble-Local Static Analyzer
    // ========================================================================

    fn analyze_attr_value_reads(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        val: &FrontEndJsxAttrValue,
        env: &mut ViewEnv,
    ) {
        if let FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(eid),
            ..
        } = val
            && let Some(raw) = self.a.prog.modules[mod_id]
                .tree
                .ui_meta
                .locate_jsx_expr_ops(
                    &self.a.prog.modules[mod_id].tree.functions[owner_fn].ops,
                    *eid,
                )
        {
            let r = self.a.trim_ir_range(mod_id, owner_fn, raw);
            self.analyze_expr_reads_and_locals(unit, mod_id, owner_fn, r, env, 0);
        }
    }

    fn analyze_dynamic_class_reads(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        c_attr: &CompiledClassAttr,
        env: &mut ViewEnv,
    ) {
        match c_attr {
            CompiledClassAttr::Static(_) => {}
            CompiledClassAttr::Cartesian {
                owner_fn, inputs, ..
            } => {
                for inp in inputs {
                    match inp {
                        CondClassInput::Bool { cond_range, .. } => {
                            self.analyze_expr_reads_and_locals(
                                unit,
                                mod_id,
                                *owner_fn,
                                cond_range.clone(),
                                env,
                                0,
                            );
                        }
                        CondClassInput::MultiBranch { cond_ranges, .. } => {
                            for cr in cond_ranges {
                                self.analyze_expr_reads_and_locals(
                                    unit,
                                    mod_id,
                                    *owner_fn,
                                    cr.clone(),
                                    env,
                                    0,
                                );
                            }
                        }
                    }
                }
            }
            CompiledClassAttr::DynamicExpr {
                owner_fn,
                expr_range,
            } => {
                let r = self.a.trim_ir_range(mod_id, *owner_fn, expr_range.clone());
                self.analyze_expr_reads_and_locals(unit, mod_id, *owner_fn, r, env, 0);
            }
        }
    }

    fn analyze_bound_value_reads(
        &mut self,
        unit: &mut UnitPlanBuilder,
        bv: &BoundValue,
        depth: usize,
    ) {
        if depth > 12 {
            return;
        }
        match bv {
            BoundValue::ModelPath { steps, .. } => {
                let mut chain = Vec::new();
                for st in steps {
                    match st {
                        ModelAccessStep::Field(f) => chain.push(f.clone()),
                        ModelAccessStep::ArrayIndexArg { .. } => {
                            unit.read_paths_d0
                                .insert(ModelPath::ArrayElements(chain.clone()));
                            break;
                        }
                        ModelAccessStep::ArrayLast => {
                            unit.read_paths_d0
                                .insert(ModelPath::ArrayStructure(chain.clone()));
                            unit.read_paths_d0
                                .insert(ModelPath::ArrayElements(chain.clone()));
                            break;
                        }
                    }
                }
                if steps.iter().all(|s| matches!(s, ModelAccessStep::Field(_))) {
                    unit.read_paths_d0.insert(ModelPath::Field(chain));
                }
            }
            BoundValue::PreambleLocal {
                owner_unit_id,
                deps_d0,
                ..
            }
            | BoundValue::FoundLinearElem {
                owner_unit_id,
                deps_d0,
                ..
            } => {
                if unit.unit_id != *owner_unit_id {
                    unit.read_paths_d0.extend(deps_d0.iter().cloned());
                }
            }
            BoundValue::CallerExpr {
                mod_id,
                fn_id,
                range,
                env,
            } => {
                let mut sub_env = (**env).clone();
                self.analyze_expr_reads_and_locals(
                    unit,
                    *mod_id,
                    *fn_id,
                    range.clone(),
                    &mut sub_env,
                    depth + 1,
                );
            }
            BoundValue::IndexedCallerExpr {
                mod_id,
                fn_id,
                arr_range,
                env,
                ..
            } => {
                let mut sub_env = (**env).clone();
                self.analyze_expr_reads_and_locals(
                    unit,
                    *mod_id,
                    *fn_id,
                    arr_range.clone(),
                    &mut sub_env,
                    depth + 1,
                );
            }
            _ => {}
        }
    }

    fn ensure_preamble_local_planned(
        &mut self,
        unit: &mut UnitPlanBuilder,
        ir_loc: u16,
        inferred_sk: Option<FlatScalarKind>,
        env: &mut ViewEnv,
    ) -> usize {
        let full_key = (unit.unit_id, env.scope_id, ir_loc);
        if let Some(BoundValue::PreambleLocal {
            owner_unit_id,
            scope_id,
            val_off,
            scalar_kind,
            ..
        }) = env.locals.get_mut(&ir_loc)
            && *owner_unit_id == unit.unit_id
            && *scope_id == env.scope_id
        {
            let vo = *val_off;
            if *scalar_kind != inferred_sk {
                *scalar_kind = None;
                self.preamble_scalar_kinds.remove(&full_key);
            }
            return vo;
        }
        let key = (env.scope_id, ir_loc);
        let val_off = if let Some(&existing) = unit.preamble_val_offs.get(&key) {
            existing
        } else {
            let v = unit.alloc_val_slot();
            unit.preamble_val_offs.insert(key, v);
            v
        };
        self.preamble_local_keys.insert(full_key);
        if let Some(sk) = inferred_sk {
            self.preamble_scalar_kinds.insert(full_key, sk);
        }
        env.locals.insert(
            ir_loc,
            BoundValue::PreambleLocal {
                owner_unit_id: unit.unit_id,
                scope_id: env.scope_id,
                ir_loc,
                val_off,
                scalar_kind: inferred_sk,
                deps_d0: unit.read_paths_d0.clone(),
            },
        );
        val_off
    }

    fn analyze_expr_reads_and_locals(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &mut ViewEnv,
        depth: usize,
    ) {
        if depth > 12 || range.is_empty() {
            return;
        }
        let mut op_labels: BTreeSet<usize> = BTreeSet::new();
        {
            let ops = &self.a.prog.modules[mod_id].tree.functions[fn_id].ops;
            for idx in range.clone() {
                if let IrOp::Bytecode(
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
                ) = ops[idx].op
                {
                    let tu = t as usize;
                    if tu >= range.start && tu <= range.end {
                        op_labels.insert(tu);
                    }
                }
            }
        }

        let mut idx = range.start;
        while idx < range.end {
            // 1. Callback prop call `props.cb(a0, ...)`
            if let Some(next_idx) = self
                .try_analyze_props_callback_call(unit, mod_id, fn_id, idx, range.end, env, depth)
            {
                idx = next_idx;
                continue;
            }
            // 2. Special field read (`FoundLinearElem?.f`, `FoundLinearElem.f`, `PropsObject.f`, `LocalRecord.f`, `ModelPath.f...`)
            if let Some(next_idx) = self.try_analyze_special_field_read(
                unit, mod_id, fn_id, idx, range.end, env, &op_labels, depth,
            ) {
                idx = next_idx;
                continue;
            }
            // 3. Inline borrow array combinator (`count`, `sum`, `min`, `max`, `includes`, `indexOf`, `some`, `every`, `find`, `findIndex`, `reduce`)
            if let Some(next_idx) = self
                .try_analyze_inline_borrow_array_op(unit, mod_id, fn_id, idx, range.end, env, depth)
            {
                idx = next_idx;
                continue;
            }

            let op_ref = &self.a.prog.modules[mod_id].tree.functions[fn_id].ops[idx].op;
            match op_ref {
                IrOp::Bytecode(Instruction::GetArg(a)) => {
                    let a = *a;
                    if let Some(bv) = env.args.get(&a).cloned() {
                        self.analyze_bound_value_reads(unit, &bv, depth + 1);
                    }
                }
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    let l = *l;
                    if let Some(bv) = env.locals.get(&l).cloned() {
                        self.analyze_bound_value_reads(unit, &bv, depth + 1);
                    }
                }
                IrOp::Bytecode(
                    Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l)
                    | Instruction::InitializeLocal(l)
                    | Instruction::SetLocal(l)
                    | Instruction::SetLocalCheck(l),
                ) => {
                    let l = *l;
                    let sk = self.a.infer_slice_scalar_kind(
                        self.summaries,
                        mod_id,
                        fn_id,
                        range.start..idx,
                        env,
                        0,
                    );
                    self.ensure_preamble_local_planned(unit, l, sk, env);
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    let cv = *cv;
                    if let Some(ResolvedSymbol::Buffer(bidx)) =
                        self.a.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
                    {
                        unit.read_paths_d0.insert(ModelPath::Buffer(bidx as u16));
                        unit.read_paths_d0
                            .insert(ModelPath::Buffer(self.a.prog.buffers[bidx].buffer_id));
                    }
                    if let Some(bv) = env.closures.get(&cv).cloned() {
                        self.analyze_bound_value_reads(unit, &bv, depth + 1);
                    }
                }
                IrOp::MakeClosure(mc) => {
                    let mc = *mc;
                    if let Some(&IrConstant::Child(cfid)) =
                        self.a.prog.modules[mod_id].tree.functions[fn_id]
                            .constants
                            .get(mc as usize)
                    {
                        let mut sub_env = self.a.derive_child_closure_env(mod_id, cfid, env);
                        self.a
                            .bind_function_param_locals(mod_id, cfid, &mut sub_env);
                        let clen = self.a.prog.modules[mod_id].tree.functions[cfid].ops.len();
                        self.analyze_expr_reads_and_locals(
                            unit,
                            mod_id,
                            cfid,
                            0..clen,
                            &mut sub_env,
                            depth + 1,
                        );
                    }
                }
                _ => {}
            }
            idx += 1;
        }
    }

    fn try_analyze_props_callback_call(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        env: &ViewEnv,
        depth: usize,
    ) -> Option<usize> {
        let matched = {
            let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if cursor + 2 < limit
                && let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op
                && let Some(pname) = ir_const_string(func, kc)
                && let Some(BoundValue::PropsObject(pmap)) =
                    self.a
                        .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), env)
                && let Some(BoundValue::CallbackArrow {
                    mod_id: cm,
                    arrow_fn_id: cf,
                    env: cenv,
                }) = pmap.get(&pname)
            {
                let mut found = None;
                for cand in (cursor + 2)..limit {
                    if let IrOp::Bytecode(Instruction::CallMethod(ac_u16)) = ops[cand].op
                        && let Some(slices) =
                            split_balanced_arg_slices(ops, (cursor + 2)..cand, usize::from(ac_u16))
                    {
                        found = Some((cand, *cm, *cf, (**cenv).clone(), slices));
                        break;
                    }
                }
                found
            } else {
                None
            }
        };
        let (call_pc, cb_mod, cb_fn, cb_env, arg_slices) = matched?;
        let mut sub_env = self.a.derive_child_closure_env(cb_mod, cb_fn, &cb_env);
        for (ai, ar) in arg_slices.iter().enumerate() {
            let bv = self
                .a
                .resolve_bound_value_of_slice(mod_id, fn_id, ar.clone(), env)
                .unwrap_or_else(|| BoundValue::CallerExpr {
                    mod_id,
                    fn_id,
                    range: ar.clone(),
                    env: Rc::new(env.clone()),
                });
            sub_env.args.insert(ai as u16, bv);
        }
        self.a
            .bind_function_param_locals(cb_mod, cb_fn, &mut sub_env);
        let ret_end = self.a.prog.modules[cb_mod].tree.functions[cb_fn]
            .ops
            .iter()
            .position(|s| matches!(s.op, IrOp::Bytecode(Instruction::Return)))
            .unwrap_or(self.a.prog.modules[cb_mod].tree.functions[cb_fn].ops.len());
        let p_end = self.a.prog.modules[cb_mod].tree.functions[cb_fn]
            .ops
            .iter()
            .position(|s| matches!(s.op, IrOp::ParameterInitializationEnd))
            .map_or(0, |p| p + 1);
        let r = self.a.trim_ir_range(cb_mod, cb_fn, p_end..ret_end);
        self.analyze_expr_reads_and_locals(unit, cb_mod, cb_fn, r, &mut sub_env, depth + 1);
        Some(call_pc + 1)
    }

    fn try_analyze_special_field_read(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        env: &ViewEnv,
        op_labels: &BTreeSet<usize>,
        depth: usize,
    ) -> Option<usize> {
        if cursor + 1 >= limit || op_labels.contains(&(cursor + 1)) {
            return None;
        }
        // Optional-chaining `foundElem?.f0[.f1...]`
        let opt_chain_found = {
            let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if let Some(BoundValue::FoundLinearElem {
                mod_id: fm,
                fn_id: ff,
                arr_range,
                env: fenv,
                owner_unit_id,
                deps_d0,
                ..
            }) = self
                .a
                .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), env)
                && cursor + 6 < limit
                && matches!(ops[cursor + 1].op, IrOp::Bytecode(Instruction::Dup))
                && matches!(
                    ops[cursor + 2].op,
                    IrOp::Bytecode(Instruction::IsUndefinedOrNull)
                )
                && let IrOp::Bytecode(Instruction::IfFalse(t_u32)) = ops[cursor + 3].op
                && let target = t_u32 as usize
                && target >= cursor + 7
                && target < limit
                && matches!(ops[cursor + 4].op, IrOp::Bytecode(Instruction::Drop))
                && matches!(ops[cursor + 5].op, IrOp::Bytecode(Instruction::Undefined))
                && let IrOp::Bytecode(Instruction::Goto(end_u32)) = ops[target - 1].op
                && let opt_end = end_u32 as usize
                && opt_end > target
                && opt_end <= limit
            {
                let mut p = target;
                let mut all_fields = true;
                let mut count = 0usize;
                while p < opt_end {
                    match ops[p].op {
                        IrOp::UiMark(_) => p += 1,
                        IrOp::Bytecode(Instruction::GetField(kc))
                            if ir_const_string(func, kc).is_some() =>
                        {
                            count += 1;
                            p += 1;
                        }
                        _ => {
                            all_fields = false;
                            break;
                        }
                    }
                }
                if all_fields && count > 0 {
                    Some((opt_end, fm, ff, arr_range, fenv, owner_unit_id, deps_d0))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((opt_end, fm, ff, arr_range, mut fenv, owner_unit_id, deps_d0)) =
            opt_chain_found
        {
            if unit.unit_id != owner_unit_id {
                unit.read_paths_d0.extend(deps_d0);
            }
            self.analyze_expr_reads_and_locals(
                unit,
                fm,
                ff,
                arr_range,
                Rc::make_mut(&mut fenv),
                depth + 1,
            );
            return Some(opt_end);
        }

        let (base_bv, fname) = {
            let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
            let IrOp::Bytecode(Instruction::GetField(kc)) = func.ops[cursor + 1].op else {
                return None;
            };
            let fnm = ir_const_string(func, kc)?;
            let bbv =
                self.a
                    .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), env)?;
            (bbv, fnm)
        };

        match base_bv {
            BoundValue::FoundLinearElem {
                mod_id: fm,
                fn_id: ff,
                arr_range,
                env: mut fenv,
                owner_unit_id,
                deps_d0,
                ..
            } => {
                let mut next_pc = cursor + 2;
                let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
                while next_pc < limit {
                    if let IrOp::Bytecode(Instruction::GetField(kc2)) = func.ops[next_pc].op
                        && ir_const_string(func, kc2).is_some()
                    {
                        next_pc += 1;
                    } else {
                        break;
                    }
                }
                if unit.unit_id != owner_unit_id {
                    unit.read_paths_d0.extend(deps_d0);
                }
                self.analyze_expr_reads_and_locals(
                    unit,
                    fm,
                    ff,
                    arr_range,
                    Rc::make_mut(&mut fenv),
                    depth + 1,
                );
                Some(next_pc)
            }
            BoundValue::PropsObject(pmap) => {
                if let Some(val_bv) = pmap.get(&fname) {
                    self.analyze_bound_value_reads(unit, val_bv, depth + 1);
                }
                Some(cursor + 2)
            }
            BoundValue::LocalRecord { .. } => Some(cursor + 2),
            BoundValue::ModelPath {
                mut steps, mut ty, ..
            } => {
                let mut fields = vec![fname];
                let mut next_pc = cursor + 2;
                {
                    let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
                    while next_pc < limit && !op_labels.contains(&next_pc) {
                        if let IrOp::Bytecode(Instruction::GetField(kc2)) = func.ops[next_pc].op
                            && let Some(fnm2) = ir_const_string(func, kc2)
                        {
                            fields.push(fnm2);
                            next_pc += 1;
                        } else {
                            break;
                        }
                    }
                }
                for (f_idx, f) in fields.iter().enumerate() {
                    let is_last = f_idx + 1 == fields.len();
                    if is_last
                        && f == "length"
                        && matches!(ty, Some(ModelType::Array(_)))
                        && steps.iter().all(|s| matches!(s, ModelAccessStep::Field(_)))
                    {
                        let arr_chain: Vec<String> = steps
                            .iter()
                            .filter_map(|s| match s {
                                ModelAccessStep::Field(af) => Some(af.clone()),
                                _ => None,
                            })
                            .collect();
                        unit.read_paths_d0
                            .insert(ModelPath::ArrayStructure(arr_chain));
                        return Some(next_pc);
                    }
                    ty = ty.and_then(|t| self.a.layout.resolve_single_field(&t, f));
                    steps.push(ModelAccessStep::Field(f.clone()));
                }
                let ext_bv = BoundValue::ModelPath {
                    steps,
                    ty,
                    key_field: None,
                };
                self.analyze_bound_value_reads(unit, &ext_bv, depth + 1);
                Some(next_pc)
            }
            _ => None,
        }
    }

    fn try_analyze_inline_borrow_array_op(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        env: &mut ViewEnv,
        depth: usize,
    ) -> Option<usize> {
        let ik = {
            let ops = &self.a.prog.modules[mod_id].tree.functions[fn_id].ops;
            let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                ops[cursor].op
            else {
                return None;
            };
            match self.a.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv) {
                Some(ResolvedSymbol::Intrinsic(ik))
                    if matches!(
                        ik,
                        IntrinsicKind::Count
                            | IntrinsicKind::Sum
                            | IntrinsicKind::Min
                            | IntrinsicKind::Max
                            | IntrinsicKind::Includes
                            | IntrinsicKind::IndexOf
                            | IntrinsicKind::Some
                            | IntrinsicKind::Every
                            | IntrinsicKind::Find
                            | IntrinsicKind::FindIndex
                            | IntrinsicKind::Reduce
                    ) =>
                {
                    ik
                }
                _ => return None,
            }
        };

        let (call_pc, argc, arg_slices) = {
            let ops = &self.a.prog.modules[mod_id].tree.functions[fn_id].ops;
            let mut found = None;
            for cand in (cursor + 2)..limit {
                if let IrOp::Bytecode(Instruction::Call(ac_u16)) = ops[cand].op
                    && ac_u16 >= 1
                    && let Some(slices) =
                        split_balanced_arg_slices(ops, (cursor + 1)..cand, usize::from(ac_u16))
                {
                    found = Some((cand, usize::from(ac_u16), slices));
                    break;
                }
            }
            found?
        };

        let arrow_fid_opt = if argc >= 2 {
            let r1 = self.a.trim_ir_range(mod_id, fn_id, arg_slices[1].clone());
            let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
            if r1.len() == 1
                && let IrOp::MakeClosure(mc) = func.ops[r1.start].op
                && let Some(IrConstant::Child(cfid)) = func.constants.get(mc as usize)
            {
                Some(*cfid)
            } else {
                None
            }
        } else {
            None
        };

        let is_value_op = matches!(ik, IntrinsicKind::Includes | IntrinsicKind::IndexOf);
        if argc >= 2 && !is_value_op && arrow_fid_opt.is_none() {
            return None;
        }

        let arr_bv = self
            .a
            .resolve_bound_value_of_slice(mod_id, fn_id, arg_slices[0].clone(), env);
        if let Some(BoundValue::ModelPath { steps, .. }) = &arr_bv
            && steps.iter().all(|s| matches!(s, ModelAccessStep::Field(_)))
        {
            let chain: Vec<String> = steps
                .iter()
                .filter_map(|s| match s {
                    ModelAccessStep::Field(f) => Some(f.clone()),
                    _ => None,
                })
                .collect();
            unit.read_paths_d0.insert(ModelPath::ArrayElements(chain));
        }

        self.analyze_expr_reads_and_locals(
            unit,
            mod_id,
            fn_id,
            arg_slices[0].clone(),
            env,
            depth + 1,
        );
        if is_value_op && argc >= 2 {
            self.analyze_expr_reads_and_locals(
                unit,
                mod_id,
                fn_id,
                arg_slices[1].clone(),
                env,
                depth + 1,
            );
        }
        if let Some(afid) = arrow_fid_opt {
            let mut aenv = self.a.derive_child_closure_env(mod_id, afid, env);
            self.a.bind_function_param_locals(mod_id, afid, &mut aenv);
            let alen = self.a.prog.modules[mod_id].tree.functions[afid].ops.len();
            self.analyze_expr_reads_and_locals(unit, mod_id, afid, 0..alen, &mut aenv, depth + 1);
        }
        if argc >= 3 {
            self.analyze_expr_reads_and_locals(
                unit,
                mod_id,
                fn_id,
                arg_slices[2].clone(),
                env,
                depth + 1,
            );
        }
        Some(call_pc + 1)
    }

    // ========================================================================
    // Event Handler Capture Slot Planning (1:1 with `ViewEmitter` Handler Pass)
    // ========================================================================

    fn plan_hoisted_node_events(
        &mut self,
        unit: &mut UnitPlanBuilder,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        event_attrs: &[(i32, FrontEndJsxAttrValue)],
        env: &ViewEnv,
    ) -> Result<(), String> {
        let before_cap_nums = unit.cap_num_slots;
        let before_cap_strs = unit.cap_str_slots;
        let group_id = self.next_group_id;
        let mut combined_mask = 0i32;
        let mut arms: Vec<PlannedHandlerArm> = Vec::new();

        for (ev_mask, attr_val) in event_attrs {
            let Some((h_mod, h_fn, outer_env)) = self
                .a
                .resolve_event_handler_arrow(mod_id, owner_fn, attr_val, env)
            else {
                continue;
            };
            let mut h_env = self.a.derive_child_closure_env(h_mod, h_fn, &outer_env);
            let param_cnt = self.a.prog.modules[h_mod].tree.functions[h_fn]
                .parameters
                .len();
            for p in 0..param_cnt {
                h_env.args.insert(
                    p as u16,
                    BoundValue::UnitArg {
                        arg_idx: (1000 + p) as u16,
                        is_string: matches!(*ev_mask, EVT_INPUT | EVT_SUBMIT | EVT_SWIPE),
                    },
                );
            }
            self.a.bind_function_param_locals(h_mod, h_fn, &mut h_env);

            let mut arm = PlannedHandlerArm {
                ev_mask: *ev_mask,
                mod_id: h_mod,
                arrow_fn_id: h_fn,
                outer_env,
                cap_num_slots: Vec::new(),
                cap_str_slots: Vec::new(),
                val_slots: Vec::new(),
            };
            let ops_len = self.a.prog.modules[h_mod].tree.functions[h_fn].ops.len();
            let mut local_slots: BTreeSet<u16> = BTreeSet::new();
            self.plan_handler_ir_slice(
                unit,
                &mut arm,
                h_mod,
                h_fn,
                0..ops_len,
                &mut h_env,
                &mut local_slots,
                *ev_mask,
                None,
                0,
            );
            combined_mask |= *ev_mask;
            arms.push(arm);
        }

        if combined_mask == 0 || arms.is_empty() {
            return Ok(());
        }

        self.next_group_id += 1;
        let ev_mask_all = event_attrs.iter().fold(0i32, |acc, (m, _)| acc | *m);
        unit.plan_handlers.push(PlannedHandler {
            node_slot,
            group_id,
            event_mask: ev_mask_all,
            cap_num_slots: (before_cap_nums..unit.cap_num_slots).collect(),
            cap_str_slots: (before_cap_strs..unit.cap_str_slots).collect(),
        });
        unit.ops.push(PlannedOp::HoistedEvents {
            node_slot,
            group_id,
            combined_mask,
            arms,
        });
        Ok(())
    }

    fn plan_handler_ir_slice(
        &mut self,
        unit: &mut UnitPlanBuilder,
        arm: &mut PlannedHandlerArm,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeSet<u16>,
        ev_mask: i32,
        expected_kind: Option<FlatScalarKind>,
        depth: usize,
    ) {
        if depth > 16 || range.is_empty() {
            return;
        }
        let mut op_labels: BTreeSet<usize> = BTreeSet::new();
        {
            let ops = &self.a.prog.modules[mod_id].tree.functions[fn_id].ops;
            for idx in range.clone() {
                if let IrOp::Bytecode(
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
                ) = ops[idx].op
                {
                    let tu = t as usize;
                    if tu >= range.start && tu <= range.end {
                        op_labels.insert(tu);
                    }
                }
            }
        }

        let mut idx = range.start;
        while idx < range.end {
            if let Some(next_idx) = self.try_plan_handler_tx_call(
                unit,
                arm,
                mod_id,
                fn_id,
                idx,
                range.end,
                h_env,
                local_slots,
                ev_mask,
                &op_labels,
                depth,
            ) {
                idx = next_idx;
                continue;
            }
            if let Some(next_idx) = self.try_plan_handler_callback_call(
                unit,
                arm,
                mod_id,
                fn_id,
                idx,
                range.end,
                h_env,
                local_slots,
                ev_mask,
                &op_labels,
                depth,
            ) {
                idx = next_idx;
                continue;
            }
            if let Some(next_idx) = self.try_plan_handler_local_write(
                unit,
                arm,
                mod_id,
                fn_id,
                idx,
                range.end,
                h_env,
                local_slots,
                ev_mask,
                &op_labels,
                depth,
            ) {
                idx = next_idx;
                continue;
            }
            // Local field read
            if idx + 1 < range.end
                && !op_labels.contains(&(idx + 1))
                && let Some(BoundValue::LocalRecord {
                    owner_unit_id,
                    fields,
                }) = self
                    .a
                    .resolve_bound_value_of_slice(mod_id, fn_id, idx..(idx + 1), h_env)
                && let IrOp::Bytecode(Instruction::GetField(kc)) =
                    self.a.prog.modules[mod_id].tree.functions[fn_id].ops[idx + 1].op
                && let Some(fnm) =
                    ir_const_string(&self.a.prog.modules[mod_id].tree.functions[fn_id], kc)
                && let Some(slot) = fields.get(&fnm)
            {
                if owner_unit_id != unit.unit_id && !matches!(slot, LocalFieldSlot::Val { .. }) {
                    arm.cap_num_slots.push(unit.alloc_cap_num_slot());
                }
                idx += 2;
                continue;
            }
            if let Some(next_idx) = self.try_plan_handler_bound_read(
                unit,
                arm,
                mod_id,
                fn_id,
                idx,
                range.end,
                h_env,
                local_slots,
                ev_mask,
                expected_kind,
                &op_labels,
                depth,
            ) {
                idx = next_idx;
                continue;
            }

            if let IrOp::MakeClosure(c_idx) =
                self.a.prog.modules[mod_id].tree.functions[fn_id].ops[idx].op
                && let Some(&IrConstant::Child(child_fid)) =
                    self.a.prog.modules[mod_id].tree.functions[fn_id]
                        .constants
                        .get(c_idx as usize)
            {
                let mut parent_env_for_child = h_env.clone();
                for &l in local_slots.iter() {
                    parent_env_for_child.locals.insert(
                        l,
                        BoundValue::HandlerLocal {
                            frame_depth: 0,
                            slot: 0,
                        },
                    );
                }
                let mut child_env =
                    self.a
                        .derive_child_closure_env(mod_id, child_fid, &parent_env_for_child);
                child_env.in_handler_closure = true;
                let param_cnt = self.a.prog.modules[mod_id].tree.functions[child_fid]
                    .parameters
                    .len();
                for p in 0..param_cnt {
                    child_env.args.insert(
                        p as u16,
                        BoundValue::HandlerLocal {
                            frame_depth: 1,
                            slot: 0,
                        },
                    );
                }
                self.a
                    .bind_function_param_locals(mod_id, child_fid, &mut child_env);
                let child_len = self.a.prog.modules[mod_id].tree.functions[child_fid]
                    .ops
                    .len();
                let mut child_locals = BTreeSet::new();
                self.plan_handler_ir_slice(
                    unit,
                    arm,
                    mod_id,
                    child_fid,
                    0..child_len,
                    &mut child_env,
                    &mut child_locals,
                    ev_mask,
                    None,
                    depth + 1,
                );
            }

            if let IrOp::Bytecode(
                Instruction::PutLocal(l)
                | Instruction::PutLocalCheck(l)
                | Instruction::InitializeLocal(l)
                | Instruction::SetLocal(l)
                | Instruction::SetLocalCheck(l),
            ) = self.a.prog.modules[mod_id].tree.functions[fn_id].ops[idx].op
            {
                local_slots.insert(l);
                h_env.locals.remove(&l);
            }
            idx += 1;
        }
    }

    fn plan_handler_target_lens_slots(
        &self,
        unit: &mut UnitPlanBuilder,
        arm: &mut PlannedHandlerArm,
        target_bv: Option<&BoundValue>,
    ) {
        let Some(BoundValue::ModelPath {
            steps, key_field, ..
        }) = target_bv
        else {
            return;
        };
        if steps.is_empty()
            || steps.iter().all(|s| matches!(s, ModelAccessStep::Field(_)))
            || steps
                .iter()
                .any(|s| matches!(s, ModelAccessStep::ArrayLast))
        {
            return;
        }
        let mut levels: Vec<(Option<(String, bool)>,)> = Vec::new();
        let mut cur_fields_count = 0usize;
        for st in steps {
            match st {
                ModelAccessStep::Field(_) => cur_fields_count += 1,
                ModelAccessStep::ArrayIndexArg {
                    key_field: step_kf, ..
                } => {
                    cur_fields_count = 0;
                    levels.push((step_kf.clone(),));
                }
                ModelAccessStep::ArrayLast => unreachable!(),
            }
        }
        if levels.len() == 1 && cur_fields_count == 0 {
            let eff_kf = levels[0].0.as_ref().or(key_field.as_ref());
            if let Some((_, is_str)) = eff_kf {
                if *is_str {
                    arm.cap_str_slots.push(unit.alloc_cap_str_slot());
                } else {
                    arm.cap_num_slots.push(unit.alloc_cap_num_slot());
                }
            } else {
                arm.cap_num_slots.push(unit.alloc_cap_num_slot());
            }
            return;
        }
        for (kf,) in &levels {
            if let Some((_, is_str)) = kf {
                if *is_str {
                    arm.cap_str_slots.push(unit.alloc_cap_str_slot());
                } else {
                    arm.cap_num_slots.push(unit.alloc_cap_num_slot());
                }
            } else {
                arm.cap_num_slots.push(unit.alloc_cap_num_slot());
            }
        }
    }

    fn plan_capture_handler_expr_slot(
        &mut self,
        unit: &mut UnitPlanBuilder,
        arm: &mut PlannedHandlerArm,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        kind: FlatScalarKind,
        h_env: &mut ViewEnv,
    ) {
        match kind {
            FlatScalarKind::String => {
                arm.cap_str_slots.push(unit.alloc_cap_str_slot());
            }
            FlatScalarKind::Boolean | FlatScalarKind::Number => {
                arm.cap_num_slots.push(unit.alloc_cap_num_slot());
            }
        }
        self.analyze_expr_reads_and_locals(unit, mod_id, fn_id, range, h_env, 0);
    }

    fn try_plan_handler_tx_call(
        &mut self,
        unit: &mut UnitPlanBuilder,
        arm: &mut PlannedHandlerArm,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeSet<u16>,
        ev_mask: i32,
        op_labels: &BTreeSet<usize>,
        depth: usize,
    ) -> Option<usize> {
        enum CallKind {
            Tx(usize),
            InlineUpdate,
        }
        let call_kind = {
            let ops = &self.a.prog.modules[mod_id].tree.functions[fn_id].ops;
            let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                ops[cursor].op
            else {
                return None;
            };
            match self.a.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv) {
                Some(ResolvedSymbol::Tx(tidx)) => CallKind::Tx(tidx),
                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Update)) => CallKind::InlineUpdate,
                _ => return None,
            }
        };

        let (call_pc, mut argc, arg_slices) = {
            let ops = &self.a.prog.modules[mod_id].tree.functions[fn_id].ops;
            let mut found = None;
            for cand in (cursor + 2)..limit {
                if let IrOp::Bytecode(Instruction::Call(ac_u16)) = ops[cand].op
                    && ac_u16 >= 1
                    && let Some(slices) =
                        split_balanced_arg_slices(ops, (cursor + 1)..cand, usize::from(ac_u16))
                {
                    found = Some((cand, usize::from(ac_u16), slices));
                    break;
                }
            }
            found?
        };

        let tx_idx = match call_kind {
            CallKind::Tx(tidx) => tidx,
            CallKind::InlineUpdate => {
                if argc != 2 {
                    return None;
                }
                let site = self
                    .a
                    .prog
                    .inline_update_txs
                    .get(&(mod_id, fn_id, cursor))?;
                argc = 1;
                site.tx_idx
            }
        };

        let txm = &self.tx_out.txs[tx_idx];
        let target_bv =
            self.a
                .resolve_bound_value_of_slice(mod_id, fn_id, arg_slices[0].clone(), h_env);
        self.plan_handler_target_lens_slots(unit, arm, target_bv.as_ref());

        let user_argc = argc.saturating_sub(1);
        let mut scalar_kinds = Vec::with_capacity(user_argc);
        let mut all_scalar = txm.user_arg_shapes.len() == user_argc;
        if all_scalar {
            for sh_opt in &txm.user_arg_shapes {
                if let Some(FlatArgShape::Scalar(k)) = sh_opt {
                    scalar_kinds.push(*k);
                } else {
                    all_scalar = false;
                    break;
                }
            }
        }

        if all_scalar {
            for (ai, ar) in arg_slices[1..argc].iter().enumerate() {
                self.plan_handler_ir_slice(
                    unit,
                    arm,
                    mod_id,
                    fn_id,
                    ar.clone(),
                    h_env,
                    local_slots,
                    ev_mask,
                    Some(scalar_kinds[ai]),
                    depth + 1,
                );
            }
        } else {
            let uses_handler_runtime = h_env.in_handler_closure
                || arg_slices[1..argc].iter().any(|ar| {
                    self.a
                        .slice_uses_handler_event_arg(mod_id, fn_id, ar.clone(), h_env)
                        || self
                            .a
                            .slice_uses_handler_local(mod_id, fn_id, ar.clone(), h_env)
                        || self.a.prog.modules[mod_id].tree.functions[fn_id].ops[ar.clone()]
                            .iter()
                            .any(|s| {
                                matches!(
                                    s.op,
                                    IrOp::Bytecode(
                                        Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)
                                    ) if local_slots.contains(&l)
                                )
                            })
                });
            if uses_handler_runtime {
                for ar in &arg_slices[1..argc] {
                    self.plan_handler_ir_slice(
                        unit,
                        arm,
                        mod_id,
                        fn_id,
                        ar.clone(),
                        h_env,
                        local_slots,
                        ev_mask,
                        None,
                        depth + 1,
                    );
                }
            } else {
                arm.val_slots.push(unit.alloc_val_slot());
                for ar in &arg_slices[1..] {
                    self.analyze_expr_reads_and_locals(unit, mod_id, fn_id, ar.clone(), h_env, 0);
                }
            }
        }

        let consume_drop = call_pc + 1 < limit
            && !op_labels.contains(&(call_pc + 1))
            && matches!(
                self.a.prog.modules[mod_id].tree.functions[fn_id].ops[call_pc + 1].op,
                IrOp::Bytecode(Instruction::Drop)
            );
        Some(call_pc + 1 + usize::from(consume_drop))
    }

    fn try_plan_handler_callback_call(
        &mut self,
        unit: &mut UnitPlanBuilder,
        arm: &mut PlannedHandlerArm,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeSet<u16>,
        ev_mask: i32,
        op_labels: &BTreeSet<usize>,
        depth: usize,
    ) -> Option<usize> {
        let matched = {
            let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if cursor + 2 < limit
                && let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op
                && let Some(pname) = ir_const_string(func, kc)
                && let Some(BoundValue::PropsObject(pmap)) =
                    self.a
                        .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), h_env)
            {
                let cb_opt = pmap.get(&pname).cloned();
                let mut call_found = None;
                for cand in (cursor + 2)..limit {
                    if let IrOp::Bytecode(Instruction::CallMethod(ac_u16)) = ops[cand].op
                        && let Some(slices) =
                            split_balanced_arg_slices(ops, (cursor + 2)..cand, usize::from(ac_u16))
                    {
                        call_found = Some((cand, cb_opt, slices));
                        break;
                    }
                }
                call_found
            } else if let Some(bv @ BoundValue::CallbackArrow { .. }) = self
                .a
                .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), h_env)
            {
                let mut call_found = None;
                for cand in (cursor + 1)..limit {
                    if let IrOp::Bytecode(Instruction::Call(ac_u16)) = ops[cand].op
                        && let Some(slices) =
                            split_balanced_arg_slices(ops, (cursor + 1)..cand, usize::from(ac_u16))
                    {
                        call_found = Some((cand, Some(bv), slices));
                        break;
                    }
                }
                call_found
            } else {
                None
            }
        };
        let (call_pc, cb_opt, arg_slices) = matched?;
        let consume_drop = call_pc + 1 < limit
            && !op_labels.contains(&(call_pc + 1))
            && matches!(
                self.a.prog.modules[mod_id].tree.functions[fn_id].ops[call_pc + 1].op,
                IrOp::Bytecode(Instruction::Drop)
            );
        let Some(BoundValue::CallbackArrow {
            mod_id: cb_mod,
            arrow_fn_id: cb_fn,
            env: cb_env,
        }) = cb_opt
        else {
            return Some(call_pc + 1 + usize::from(consume_drop));
        };

        let mut sub_h_env = self.a.derive_child_closure_env(cb_mod, cb_fn, &cb_env);
        for (ai, ar) in arg_slices.iter().enumerate() {
            let trimmed = self.a.trim_ir_range(mod_id, fn_id, ar.clone());
            let symbolic = self
                .a
                .resolve_bound_value_of_slice(mod_id, fn_id, trimmed.clone(), h_env)
                .filter(|bv| {
                    matches!(
                        bv,
                        BoundValue::ModelPath { .. }
                            | BoundValue::LocalRecord { .. }
                            | BoundValue::PropsObject(_)
                            | BoundValue::CallbackArrow { .. }
                            | BoundValue::ConstNum(_)
                            | BoundValue::ConstBool(_)
                            | BoundValue::ConstStr(_)
                            | BoundValue::ConstUndefined
                    )
                });
            if let Some(sbv) = symbolic {
                sub_h_env.args.insert(ai as u16, sbv);
            } else {
                self.plan_handler_ir_slice(
                    unit,
                    arm,
                    mod_id,
                    fn_id,
                    trimmed,
                    h_env,
                    local_slots,
                    ev_mask,
                    None,
                    depth + 1,
                );
                sub_h_env.args.insert(
                    ai as u16,
                    BoundValue::HandlerLocal {
                        frame_depth: 0,
                        slot: 0,
                    },
                );
            }
        }
        self.a
            .bind_function_param_locals(cb_mod, cb_fn, &mut sub_h_env);
        let cb_len = self.a.prog.modules[cb_mod].tree.functions[cb_fn].ops.len();
        let mut sub_locals: BTreeSet<u16> = BTreeSet::new();
        self.plan_handler_ir_slice(
            unit,
            arm,
            cb_mod,
            cb_fn,
            0..cb_len,
            &mut sub_h_env,
            &mut sub_locals,
            ev_mask,
            None,
            depth + 1,
        );
        Some(call_pc + 1 + usize::from(consume_drop))
    }

    fn try_plan_handler_local_write(
        &mut self,
        unit: &mut UnitPlanBuilder,
        arm: &mut PlannedHandlerArm,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeSet<u16>,
        ev_mask: i32,
        op_labels: &BTreeSet<usize>,
        depth: usize,
    ) -> Option<usize> {
        let (owner_unit_id, base_fields) = {
            let BoundValue::LocalRecord {
                owner_unit_id,
                fields,
            } = self
                .a
                .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), h_env)?
            else {
                return None;
            };
            (owner_unit_id, fields)
        };

        let postfix_match = {
            let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if cursor + 4 < limit
                && let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op
                && matches!(
                    ops[cursor + 2].op,
                    IrOp::Bytecode(Instruction::PostInc | Instruction::PostDec)
                )
                && matches!(ops[cursor + 3].op, IrOp::Bytecode(Instruction::Perm3))
                && matches!(ops[cursor + 4].op, IrOp::Bytecode(Instruction::PutField(k2)) if k2 == kc)
                && let Some(fnm) = ir_const_string(func, kc)
            {
                let has_drop = cursor + 5 < limit
                    && !op_labels.contains(&(cursor + 5))
                    && matches!(ops[cursor + 5].op, IrOp::Bytecode(Instruction::Drop));
                Some((fnm, cursor + 5 + usize::from(has_drop)))
            } else {
                None
            }
        };
        if let Some((prop_name, stmt_end)) = postfix_match
            && matches!(
                base_fields.get(&prop_name),
                Some(LocalFieldSlot::Num { .. })
            )
        {
            if owner_unit_id != unit.unit_id {
                arm.cap_num_slots.push(unit.alloc_cap_num_slot());
            }
            return Some(stmt_end);
        }

        let write_match = {
            let func = &self.a.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if cursor + 1 < limit
                && let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op
                && let Some(fnm) = ir_const_string(func, kc)
            {
                let mut stack_depth: i32 = 1;
                let mut found_ve = None;
                let mut p = cursor + 2;
                while p < limit {
                    if stack_depth == 1
                        && p + 1 < limit
                        && matches!(ops[p].op, IrOp::Bytecode(Instruction::Insert2))
                        && matches!(ops[p + 1].op, IrOp::Bytecode(Instruction::PutField(k2)) if k2 == kc)
                    {
                        found_ve = Some(p);
                        break;
                    }
                    let Some((pops, pushes)) = (match &ops[p].op {
                        IrOp::Bytecode(i) => insn_stack_effect(i).map(|(po, pu, _)| (po, pu)),
                        IrOp::PushConstant(_) | IrOp::MakeClosure(_) => Some((0, 1)),
                        IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_) => Some((0, 0)),
                        _ => None,
                    }) else {
                        break;
                    };
                    if stack_depth < pops {
                        break;
                    }
                    stack_depth = stack_depth - pops + pushes;
                    p += 1;
                }
                found_ve.map(|ve| {
                    let has_drop = ve + 2 < limit
                        && !op_labels.contains(&(ve + 2))
                        && matches!(ops[ve + 2].op, IrOp::Bytecode(Instruction::Drop));
                    (fnm, (cursor + 2)..ve, ve + 2 + usize::from(has_drop))
                })
            } else if let Some(ve) = find_n_values_end_until(ops, cursor + 1, limit, 1, |ve| {
                ve + 1 < limit
                    && matches!(ops[ve].op, IrOp::Bytecode(Instruction::Insert2))
                    && matches!(ops[ve + 1].op, IrOp::Bytecode(Instruction::PutField(_)))
            }) && let IrOp::Bytecode(Instruction::PutField(kc)) = ops[ve + 1].op
                && let Some(fnm) = ir_const_string(func, kc)
            {
                let has_drop = ve + 2 < limit
                    && !op_labels.contains(&(ve + 2))
                    && matches!(ops[ve + 2].op, IrOp::Bytecode(Instruction::Drop));
                Some((fnm, (cursor + 1)..ve, ve + 2 + usize::from(has_drop)))
            } else {
                None
            }
        };
        let (prop_name, rhs_range, stmt_end) = write_match?;
        let slot = base_fields.get(&prop_name)?;
        let expected_sk = match slot {
            LocalFieldSlot::Num { is_bool, .. } => {
                if *is_bool {
                    FlatScalarKind::Boolean
                } else {
                    FlatScalarKind::Number
                }
            }
            LocalFieldSlot::Str { .. } => FlatScalarKind::String,
            LocalFieldSlot::Val { .. } => return None,
        };
        if owner_unit_id != unit.unit_id {
            arm.cap_num_slots.push(unit.alloc_cap_num_slot());
        }
        self.plan_handler_ir_slice(
            unit,
            arm,
            mod_id,
            fn_id,
            rhs_range,
            h_env,
            local_slots,
            ev_mask,
            Some(expected_sk),
            depth + 1,
        );
        Some(stmt_end)
    }

    fn try_plan_handler_bound_read(
        &mut self,
        unit: &mut UnitPlanBuilder,
        arm: &mut PlannedHandlerArm,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &BTreeSet<u16>,
        ev_mask: i32,
        expected_kind: Option<FlatScalarKind>,
        op_labels: &BTreeSet<usize>,
        depth: usize,
    ) -> Option<usize> {
        let is_ident_start = matches!(
            self.a.prog.modules[mod_id].tree.functions[fn_id].ops[cursor].op,
            IrOp::Bytecode(
                Instruction::GetArg(_)
                    | Instruction::GetLocal(_)
                    | Instruction::GetLocalCheck(_)
                    | Instruction::GetVarRef(_)
                    | Instruction::GetVarRefCheck(_)
            )
        );
        if is_ident_start {
            if let IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) =
                self.a.prog.modules[mod_id].tree.functions[fn_id].ops[cursor].op
                && local_slots.contains(&l)
            {
                return None;
            }
            if let Some(single_bv) =
                self.a
                    .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), h_env)
            {
                match single_bv {
                    BoundValue::UnitArg { arg_idx: 1000, .. }
                    | BoundValue::UnitArg { arg_idx: 1001, .. }
                    | BoundValue::HandlerLocal { .. } => return Some(cursor + 1),
                    BoundValue::CallerExpr {
                        mod_id: cm,
                        fn_id: cf,
                        range: cr,
                        env: cenv,
                    } => {
                        let mut sub_env = (*cenv).clone();
                        if self
                            .a
                            .slice_uses_handler_event_arg(cm, cf, cr.clone(), &sub_env)
                            || self
                                .a
                                .slice_uses_handler_local(cm, cf, cr.clone(), &sub_env)
                        {
                            let mut sub_locals = BTreeSet::new();
                            self.plan_handler_ir_slice(
                                unit,
                                arm,
                                cm,
                                cf,
                                cr,
                                &mut sub_env,
                                &mut sub_locals,
                                ev_mask,
                                expected_kind,
                                depth + 1,
                            );
                            return Some(cursor + 1);
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some((slice_end, sk)) = self.a.match_pure_total_handler_scalar_slice(
            self.summaries,
            mod_id,
            fn_id,
            cursor,
            limit,
            h_env,
            &|l| local_slots.contains(&l),
            &|pc| op_labels.contains(&pc),
            expected_kind,
        ) {
            self.plan_capture_handler_expr_slot(
                unit,
                arm,
                mod_id,
                fn_id,
                cursor..slice_end,
                sk,
                h_env,
            );
            return Some(slice_end);
        }

        if is_ident_start
            && let Some((chain_end, const_bv)) = self.a.resolve_static_const_bound_chain(
                mod_id,
                fn_id,
                cursor,
                limit,
                h_env,
                &|pc| op_labels.contains(&pc),
            )
        {
            let _ = const_bv;
            return Some(chain_end);
        }

        None
    }
}

#[derive(Clone, Debug)]
enum HandlerHoistVal {
    Scalar {
        kind: FlatScalarKind,
        touches_view: bool,
    },
    PreambleVal {
        kind: FlatScalarKind,
        touches_view: bool,
    },
    NullOrUndef {
        touches_view: bool,
    },
    Model {
        ty: ModelType,
        touches_view: bool,
    },
    Props(BTreeMap<String, BoundValue>),
    GlobalObj(String),
    MethodName(String),
    PureHelper(FlatScalarKind),
    BorrowIntrinsic(IntrinsicKind),
    InlineArrow(FunctionId),
}

impl HandlerHoistVal {
    fn scalar_kind_and_tv(&self) -> Option<(FlatScalarKind, bool)> {
        match self {
            Self::Scalar { kind, touches_view } | Self::PreambleVal { kind, touches_view } => {
                Some((*kind, *touches_view))
            }
            _ => None,
        }
    }

    fn scalar_or_null_touches_view(&self) -> Option<bool> {
        match self {
            Self::Scalar { touches_view, .. }
            | Self::PreambleVal { touches_view, .. }
            | Self::NullOrUndef { touches_view } => Some(*touches_view),
            _ => None,
        }
    }

    fn any_value_touches_view(&self) -> Option<bool> {
        match self {
            Self::Scalar { touches_view, .. }
            | Self::PreambleVal { touches_view, .. }
            | Self::NullOrUndef { touches_view }
            | Self::Model { touches_view, .. } => Some(*touches_view),
            _ => None,
        }
    }
}

impl<'a> ViewAnalysis<'a> {
    pub(crate) fn resolve_static_const_bound_chain(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &ViewEnv,
        is_label: &dyn Fn(usize) -> bool,
    ) -> Option<(usize, BoundValue)> {
        let mut best: Option<(usize, BoundValue)> = None;
        let mut end = cursor + 1;
        while end <= limit {
            if end > cursor + 1 && is_label(end - 1) {
                break;
            }
            if let Some(bv) = self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..end, h_env) {
                best = Some((end, bv));
                if end < limit
                    && !is_label(end)
                    && matches!(
                        self.prog.modules[mod_id].tree.functions[fn_id].ops[end].op,
                        IrOp::Bytecode(Instruction::GetField(_))
                    )
                {
                    end += 1;
                    continue;
                }
            }
            break;
        }
        let (chain_end, bv) = best?;
        match bv {
            BoundValue::ConstNum(_)
            | BoundValue::ConstBool(_)
            | BoundValue::ConstStr(_)
            | BoundValue::ConstUndefined => Some((chain_end, bv)),
            _ => None,
        }
    }

    pub(crate) fn infer_slice_scalar_kind(
        &self,
        summaries: &ProgramSummaries,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
        depth: usize,
    ) -> Option<FlatScalarKind> {
        if depth > 8 {
            return None;
        }
        let r = self.trim_ir_range(mod_id, fn_id, range);
        if r.is_empty() {
            return None;
        }
        if let Some(bv) = self.resolve_bound_value_of_slice(mod_id, fn_id, r.clone(), env) {
            match bv {
                BoundValue::ConstBool(_) => return Some(FlatScalarKind::Boolean),
                BoundValue::ConstStr(_) => return Some(FlatScalarKind::String),
                BoundValue::ConstNum(_) => return Some(FlatScalarKind::Number),
                BoundValue::UnitArg { is_string, .. }
                | BoundValue::BuilderLocal { is_string, .. } => {
                    return Some(if is_string {
                        FlatScalarKind::String
                    } else {
                        FlatScalarKind::Number
                    });
                }
                BoundValue::FocusScopeLocal { .. } => return Some(FlatScalarKind::Number),
                BoundValue::ModelPath { ty: Some(t), .. } => {
                    return match t {
                        ModelType::Number => Some(FlatScalarKind::Number),
                        ModelType::Boolean => Some(FlatScalarKind::Boolean),
                        ModelType::String | ModelType::StringEnum(_) => {
                            Some(FlatScalarKind::String)
                        }
                        _ => None,
                    };
                }
                BoundValue::PreambleLocal { scalar_kind, .. } => return scalar_kind,
                BoundValue::CallerExpr {
                    mod_id: cm,
                    fn_id: cf,
                    range: cr,
                    env: cenv,
                } => {
                    return self.infer_slice_scalar_kind(summaries, cm, cf, cr, &cenv, depth + 1);
                }
                _ => {}
            }
        }

        let tree = &self.prog.modules[mod_id].tree;
        let func = &tree.functions[fn_id];
        let ops = &func.ops;

        let classify_at = |end_excl: usize| -> Option<FlatScalarKind> {
            if end_excl <= r.start || end_excl > ops.len() {
                return None;
            }
            let mut p = end_excl - 1;
            while p > r.start
                && matches!(
                    ops[p].op,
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
            match &ops[p].op {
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
                    | Instruction::In
                    | Instruction::InstanceOf
                    | Instruction::IsUndefinedOrNull,
                ) => Some(FlatScalarKind::Boolean),
                IrOp::Bytecode(
                    Instruction::PushI32(_)
                    | Instruction::Sub
                    | Instruction::Mul
                    | Instruction::Div
                    | Instruction::Mod
                    | Instruction::Pow
                    | Instruction::Shl
                    | Instruction::Sar
                    | Instruction::Shr
                    | Instruction::BitAnd
                    | Instruction::BitOr
                    | Instruction::BitXor
                    | Instruction::BitNot
                    | Instruction::Plus
                    | Instruction::Neg
                    | Instruction::Inc
                    | Instruction::Dec
                    | Instruction::PostInc
                    | Instruction::PostDec,
                ) => Some(FlatScalarKind::Number),
                IrOp::TemplateCall { .. } => Some(FlatScalarKind::String),
                IrOp::PushConstant(kc) | IrOp::Bytecode(Instruction::PushConst(kc)) => {
                    match func.constants.get(*kc as usize)? {
                        IrConstant::Primitive(PrimitiveValue::String(_))
                        | IrConstant::AtomString(_) => Some(FlatScalarKind::String),
                        IrConstant::Primitive(
                            PrimitiveValue::Int(_) | PrimitiveValue::Float(_),
                        ) => Some(FlatScalarKind::Number),
                        _ => None,
                    }
                }
                IrOp::Bytecode(
                    Instruction::GetArg(_)
                    | Instruction::GetLocal(_)
                    | Instruction::GetLocalCheck(_)
                    | Instruction::GetVarRef(_)
                    | Instruction::GetVarRefCheck(_),
                ) => {
                    if let Some((_, cbv)) =
                        self.resolve_static_const_bound_chain(mod_id, fn_id, p, p + 1, env, &|_| {
                            false
                        })
                    {
                        match cbv {
                            BoundValue::ConstBool(_) => return Some(FlatScalarKind::Boolean),
                            BoundValue::ConstStr(_) => return Some(FlatScalarKind::String),
                            BoundValue::ConstNum(_) => return Some(FlatScalarKind::Number),
                            _ => {}
                        }
                    }
                    match self.resolve_bound_value_of_slice(mod_id, fn_id, p..(p + 1), env)? {
                        BoundValue::ConstBool(_) => Some(FlatScalarKind::Boolean),
                        BoundValue::ConstStr(_) => Some(FlatScalarKind::String),
                        BoundValue::ConstNum(_) => Some(FlatScalarKind::Number),
                        BoundValue::PreambleLocal { scalar_kind, .. } => scalar_kind,
                        BoundValue::ModelPath { ty: Some(t), .. } => match t {
                            ModelType::Number => Some(FlatScalarKind::Number),
                            ModelType::Boolean => Some(FlatScalarKind::Boolean),
                            ModelType::String | ModelType::StringEnum(_) => {
                                Some(FlatScalarKind::String)
                            }
                            _ => None,
                        },
                        BoundValue::CallerExpr {
                            mod_id: cm,
                            fn_id: cf,
                            range: cr,
                            env: cenv,
                        } => self.infer_slice_scalar_kind(summaries, cm, cf, cr, &cenv, depth + 1),
                        _ => None,
                    }
                }
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    let fnm = ir_const_string(func, *kc)?;
                    if let Some(er) = tree.ui_meta.find_expr_range_for_op(fn_id, p) {
                        if let Some((_, cbv)) = self.resolve_static_const_bound_chain(
                            mod_id,
                            fn_id,
                            er.op_start,
                            p + 1,
                            env,
                            &|_| false,
                        ) {
                            match cbv {
                                BoundValue::ConstBool(_) => return Some(FlatScalarKind::Boolean),
                                BoundValue::ConstStr(_) => return Some(FlatScalarKind::String),
                                BoundValue::ConstNum(_) => return Some(FlatScalarKind::Number),
                                _ => {}
                            }
                        }
                        if let Some(bv) = self.resolve_bound_value_of_slice(
                            mod_id,
                            fn_id,
                            er.op_start..(p + 1),
                            env,
                        ) {
                            match bv {
                                BoundValue::ModelPath { ty: Some(t), .. } => match t {
                                    ModelType::Number => return Some(FlatScalarKind::Number),
                                    ModelType::Boolean => return Some(FlatScalarKind::Boolean),
                                    ModelType::String | ModelType::StringEnum(_) => {
                                        return Some(FlatScalarKind::String);
                                    }
                                    _ => {}
                                },
                                BoundValue::ConstBool(_) => return Some(FlatScalarKind::Boolean),
                                BoundValue::ConstStr(_) => return Some(FlatScalarKind::String),
                                BoundValue::ConstNum(_) => return Some(FlatScalarKind::Number),
                                _ => {}
                            }
                        }
                    }
                    if fnm == "length" {
                        return Some(FlatScalarKind::Number);
                    }
                    let mut struct_sk: Option<FlatScalarKind> = None;
                    for s in &self.layout.structs {
                        for f in &s.fields {
                            if f.name == fnm {
                                let fk = match f.ty {
                                    ModelType::Number => FlatScalarKind::Number,
                                    ModelType::Boolean => FlatScalarKind::Boolean,
                                    ModelType::String | ModelType::StringEnum(_) => {
                                        FlatScalarKind::String
                                    }
                                    _ => return None,
                                };
                                if let Some(prev) = struct_sk {
                                    if prev != fk {
                                        return None;
                                    }
                                } else {
                                    struct_sk = Some(fk);
                                }
                            }
                        }
                    }
                    struct_sk
                }
                IrOp::Bytecode(Instruction::Add) => {
                    for sop in &ops[r.start..p] {
                        match &sop.op {
                            IrOp::TemplateCall { .. } => return Some(FlatScalarKind::String),
                            IrOp::PushConstant(kc) | IrOp::Bytecode(Instruction::PushConst(kc)) => {
                                if matches!(
                                    func.constants.get(*kc as usize),
                                    Some(
                                        IrConstant::Primitive(PrimitiveValue::String(_))
                                            | IrConstant::AtomString(_)
                                    )
                                ) {
                                    return Some(FlatScalarKind::String);
                                }
                            }
                            IrOp::Bytecode(
                                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l),
                            ) => {
                                if matches!(
                                    env.locals.get(l),
                                    Some(BoundValue::PreambleLocal {
                                        scalar_kind: Some(FlatScalarKind::String),
                                        ..
                                    })
                                ) {
                                    return Some(FlatScalarKind::String);
                                }
                            }
                            IrOp::Bytecode(Instruction::GetField(kc)) => {
                                if let Some(fnm) = ir_const_string(func, *kc)
                                    && self.layout.structs.iter().any(|s| {
                                        s.fields.iter().any(|f| {
                                            f.name == fnm
                                                && matches!(
                                                    f.ty,
                                                    ModelType::String | ModelType::StringEnum(_)
                                                )
                                        })
                                    })
                                {
                                    return Some(FlatScalarKind::String);
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(FlatScalarKind::Number)
                }
                IrOp::Bytecode(Instruction::Call(_)) => {
                    let er = tree.ui_meta.find_expr_range_for_op(fn_id, p)?;
                    let mut cp = er.op_start;
                    while cp < er.split_op && matches!(ops[cp].op, IrOp::UiMark(_)) {
                        cp += 1;
                    }
                    if cp >= er.split_op {
                        return None;
                    }
                    match ops[cp].op {
                        IrOp::Bytecode(
                            Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                        ) => match self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)? {
                            ResolvedSymbol::Helper(hid) => {
                                match summaries.helpers.get(hid)?.return_scalar_kind? {
                                    HelperScalarKind::Number => Some(FlatScalarKind::Number),
                                    HelperScalarKind::Boolean => Some(FlatScalarKind::Boolean),
                                    HelperScalarKind::String => Some(FlatScalarKind::String),
                                }
                            }
                            ResolvedSymbol::Intrinsic(ik) => match ik {
                                IntrinsicKind::Count
                                | IntrinsicKind::Sum
                                | IntrinsicKind::Min
                                | IntrinsicKind::Max
                                | IntrinsicKind::IndexOf
                                | IntrinsicKind::FindIndex => Some(FlatScalarKind::Number),
                                IntrinsicKind::Includes
                                | IntrinsicKind::Some
                                | IntrinsicKind::Every => Some(FlatScalarKind::Boolean),
                                IntrinsicKind::Cx => Some(FlatScalarKind::String),
                                _ => None,
                            },
                            _ => None,
                        },
                        IrOp::Bytecode(Instruction::GetVar(cv) | Instruction::GetVarUndef(cv)) => {
                            match self
                                .prog
                                .resolve_fn_global_name(mod_id, fn_id, cv)?
                                .as_str()
                            {
                                "String" => Some(FlatScalarKind::String),
                                "Number" | "parseInt" | "parseFloat" => {
                                    Some(FlatScalarKind::Number)
                                }
                                "Boolean" | "isNaN" | "isFinite" => Some(FlatScalarKind::Boolean),
                                _ => None,
                            }
                        }
                        _ => None,
                    }
                }
                IrOp::Bytecode(Instruction::CallMethod(_)) => {
                    let er = tree.ui_meta.find_expr_range_for_op(fn_id, p)?;
                    let mut mp = er.split_op;
                    while mp < p && matches!(ops[mp].op, IrOp::UiMark(_)) {
                        mp += 1;
                    }
                    let IrOp::Bytecode(Instruction::GetField2(mkc)) = ops.get(mp)?.op else {
                        return None;
                    };
                    let mname = ir_const_string(func, mkc)?;
                    match mname.as_str() {
                        "trim" | "trimStart" | "trimEnd" | "slice" | "substring"
                        | "toLowerCase" | "toUpperCase" | "padStart" | "padEnd" | "repeat"
                        | "replace" | "replaceAll" | "charAt" | "toFixed" | "toString" | "join" => {
                            Some(FlatScalarKind::String)
                        }
                        "startsWith" | "endsWith" | "includes" | "isFinite" | "isInteger"
                        | "isNaN" | "isSafeInteger" => Some(FlatScalarKind::Boolean),
                        "indexOf" | "lastIndexOf" | "charCodeAt" | "codePointAt" | "abs"
                        | "min" | "max" | "floor" | "ceil" | "round" | "trunc" | "sign"
                        | "sqrt" | "pow" | "hypot" | "clz32" | "imul" | "fround" | "sin"
                        | "cos" | "tan" | "atan2" | "log" | "exp" => Some(FlatScalarKind::Number),
                        _ => None,
                    }
                }
                _ => None,
            }
        };

        let tail_sk = classify_at(r.end)?;
        for (j_idx, jsop) in ops.iter().enumerate().take(r.end).skip(r.start) {
            if let IrOp::Bytecode(
                Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
            ) = jsop.op
                && t as usize == r.end
                && classify_at(j_idx) != Some(tail_sk)
            {
                return None;
            }
        }
        Some(tail_sk)
    }

    fn bound_value_to_hoist_val(
        &self,
        summaries: &ProgramSummaries,
        mod_id: ModuleId,
        fn_id: FunctionId,
        op_idx: usize,
        bv: &BoundValue,
        h_env: &ViewEnv,
        expected_kind: Option<FlatScalarKind>,
    ) -> Option<HandlerHoistVal> {
        match bv {
            BoundValue::UnitArg { arg_idx, .. } if *arg_idx >= 1000 => None,
            BoundValue::HandlerLocal { .. }
            | BoundValue::LocalRecord { .. }
            | BoundValue::CallbackArrow { .. }
            | BoundValue::SlotTemplate(_) => None,
            BoundValue::ConstNum(_) => Some(HandlerHoistVal::Scalar {
                kind: FlatScalarKind::Number,
                touches_view: false,
            }),
            BoundValue::ConstBool(_) => Some(HandlerHoistVal::Scalar {
                kind: FlatScalarKind::Boolean,
                touches_view: false,
            }),
            BoundValue::ConstStr(_) => Some(HandlerHoistVal::Scalar {
                kind: FlatScalarKind::String,
                touches_view: false,
            }),
            BoundValue::ConstUndefined => Some(HandlerHoistVal::NullOrUndef {
                touches_view: false,
            }),
            BoundValue::PropsObject(pmap) => Some(HandlerHoistVal::Props(pmap.clone())),
            BoundValue::UnitArg { is_string, .. } | BoundValue::BuilderLocal { is_string, .. } => {
                Some(HandlerHoistVal::Scalar {
                    kind: if *is_string {
                        FlatScalarKind::String
                    } else {
                        FlatScalarKind::Number
                    },
                    touches_view: true,
                })
            }
            BoundValue::FocusScopeLocal { .. } => Some(HandlerHoistVal::Scalar {
                kind: FlatScalarKind::Number,
                touches_view: true,
            }),
            BoundValue::ModelPath { ty: Some(t), .. } => match t {
                ModelType::Number => Some(HandlerHoistVal::Scalar {
                    kind: FlatScalarKind::Number,
                    touches_view: true,
                }),
                ModelType::Boolean => Some(HandlerHoistVal::Scalar {
                    kind: FlatScalarKind::Boolean,
                    touches_view: true,
                }),
                ModelType::String | ModelType::StringEnum(_) => Some(HandlerHoistVal::Scalar {
                    kind: FlatScalarKind::String,
                    touches_view: true,
                }),
                other => Some(HandlerHoistVal::Model {
                    ty: other.clone(),
                    touches_view: true,
                }),
            },
            BoundValue::ModelPath { ty: None, .. } => None,
            BoundValue::FoundLinearElem {
                mod_id: fm,
                fn_id: ff,
                arr_range,
                env: fenv,
                ..
            } => {
                if let Some(BoundValue::ModelPath {
                    ty: Some(ModelType::Array(inner)),
                    ..
                }) = self.resolve_bound_value_of_slice(*fm, *ff, arr_range.clone(), fenv)
                {
                    Some(HandlerHoistVal::Model {
                        ty: ModelType::Nullable(inner),
                        touches_view: true,
                    })
                } else {
                    None
                }
            }
            BoundValue::CallerExpr {
                mod_id: cm,
                fn_id: cf,
                range: cr,
                env: cenv,
            } => {
                if self.slice_uses_handler_event_arg(*cm, *cf, cr.clone(), cenv)
                    || self.slice_uses_handler_local(*cm, *cf, cr.clone(), cenv)
                {
                    None
                } else if let Some(sk) =
                    self.infer_slice_scalar_kind(summaries, *cm, *cf, cr.clone(), cenv, 0)
                {
                    Some(HandlerHoistVal::Scalar {
                        kind: sk,
                        touches_view: true,
                    })
                } else {
                    let sk = self.infer_handler_bound_scalar_kind(
                        *cm,
                        *cf,
                        cr.clone(),
                        cenv,
                        expected_kind,
                    );
                    Some(HandlerHoistVal::PreambleVal {
                        kind: sk,
                        touches_view: true,
                    })
                }
            }
            BoundValue::PreambleLocal {
                scalar_kind: Some(sk),
                ..
            } => Some(HandlerHoistVal::Scalar {
                kind: *sk,
                touches_view: true,
            }),
            BoundValue::PreambleLocal {
                scalar_kind: None, ..
            } => {
                if let Some(ek) = expected_kind {
                    Some(HandlerHoistVal::PreambleVal {
                        kind: ek,
                        touches_view: true,
                    })
                } else {
                    Some(HandlerHoistVal::NullOrUndef { touches_view: true })
                }
            }
            BoundValue::ValSlot { .. }
            | BoundValue::SharedArrayElem { .. }
            | BoundValue::IndexedCallerExpr { .. } => {
                let sk = self.infer_handler_bound_scalar_kind(
                    mod_id,
                    fn_id,
                    op_idx..(op_idx + 1),
                    h_env,
                    expected_kind,
                );
                Some(HandlerHoistVal::PreambleVal {
                    kind: sk,
                    touches_view: true,
                })
            }
        }
    }

    fn is_inline_arrow_pure_total(&self, mod_id: ModuleId, arrow_fid: FunctionId) -> bool {
        let func = &self.prog.modules[mod_id].tree.functions[arrow_fid];
        if func.execution_kind != crate::engine::code::function::metadata::FunctionKind::Normal {
            return false;
        }
        for sop in &func.ops {
            if let IrOp::Bytecode(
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
                | Instruction::Construct(_)
                | Instruction::Call(_)
                | Instruction::CallMethod(_),
            ) = &sop.op
            {
                return false;
            }
        }
        true
    }

    /// Match the longest balanced, branchless, pure & total render-time sub-expression starting
    /// at `cursor` within `cursor..limit` whose static exit value is a primitive scalar
    /// (`number | boolean | string`) and depends on at least one borrowed view binding.
    pub(crate) fn match_pure_total_handler_scalar_slice(
        &self,
        summaries: &ProgramSummaries,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &ViewEnv,
        is_handler_local: &dyn Fn(u16) -> bool,
        is_label: &dyn Fn(usize) -> bool,
        expected_kind: Option<FlatScalarKind>,
    ) -> Option<(usize, FlatScalarKind)> {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        if cursor >= limit || cursor >= ops.len() {
            return None;
        }

        let can_start = matches!(
            ops[cursor].op,
            IrOp::PushConstant(_)
                | IrOp::Bytecode(
                    Instruction::GetArg(_)
                        | Instruction::GetLocal(_)
                        | Instruction::GetLocalCheck(_)
                        | Instruction::GetVarRef(_)
                        | Instruction::GetVarRefCheck(_)
                        | Instruction::GetVar(_)
                        | Instruction::GetVarUndef(_)
                        | Instruction::PushI32(_)
                        | Instruction::PushConst(_)
                        | Instruction::PushTrue
                        | Instruction::PushFalse
                        | Instruction::Null
                        | Instruction::Undefined
                )
        );
        if !can_start {
            return None;
        }

        let mut stack: Vec<HandlerHoistVal> = Vec::with_capacity(8);
        let mut best: Option<(usize, FlatScalarKind)> = None;

        for (idx, sop) in ops
            .iter()
            .enumerate()
            .take(limit.min(ops.len()))
            .skip(cursor)
        {
            if idx > cursor && is_label(idx) {
                break;
            }
            match &sop.op {
                IrOp::UiMark(_)
                | IrOp::EnterScope(_)
                | IrOp::LeaveScope(_)
                | IrOp::ParameterInitializationEnd
                | IrOp::Bytecode(
                    Instruction::SetName(_)
                    | Instruction::CloseLocal(_)
                    | Instruction::SetLocalUninitialized(_),
                ) => {}
                IrOp::Bytecode(Instruction::PushI32(_)) => {
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::Number,
                        touches_view: false,
                    });
                }
                IrOp::Bytecode(Instruction::PushTrue | Instruction::PushFalse) => {
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::Boolean,
                        touches_view: false,
                    });
                }
                IrOp::Bytecode(Instruction::Null | Instruction::Undefined) => {
                    stack.push(HandlerHoistVal::NullOrUndef {
                        touches_view: false,
                    });
                }
                IrOp::PushConstant(kc) | IrOp::Bytecode(Instruction::PushConst(kc)) => {
                    match func.constants.get(*kc as usize)? {
                        IrConstant::Primitive(PrimitiveValue::String(_))
                        | IrConstant::AtomString(_) => {
                            stack.push(HandlerHoistVal::Scalar {
                                kind: FlatScalarKind::String,
                                touches_view: false,
                            });
                        }
                        IrConstant::Primitive(
                            PrimitiveValue::Float(_) | PrimitiveValue::Int(_),
                        ) => {
                            stack.push(HandlerHoistVal::Scalar {
                                kind: FlatScalarKind::Number,
                                touches_view: false,
                            });
                        }
                        _ => break,
                    }
                }
                IrOp::MakeClosure(mc) => {
                    if let Some(IrConstant::Child(cfid)) = func.constants.get(*mc as usize) {
                        stack.push(HandlerHoistVal::InlineArrow(*cfid));
                    } else {
                        break;
                    }
                }
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    if is_handler_local(*l) {
                        break;
                    }
                    let Some(bv) =
                        self.resolve_bound_value_of_slice(mod_id, fn_id, idx..(idx + 1), h_env)
                    else {
                        break;
                    };
                    let Some(hv) = self.bound_value_to_hoist_val(
                        summaries,
                        mod_id,
                        fn_id,
                        idx,
                        &bv,
                        h_env,
                        expected_kind,
                    ) else {
                        break;
                    };
                    stack.push(hv);
                }
                IrOp::Bytecode(Instruction::GetArg(_)) => {
                    let Some(bv) =
                        self.resolve_bound_value_of_slice(mod_id, fn_id, idx..(idx + 1), h_env)
                    else {
                        break;
                    };
                    let Some(hv) = self.bound_value_to_hoist_val(
                        summaries,
                        mod_id,
                        fn_id,
                        idx,
                        &bv,
                        h_env,
                        expected_kind,
                    ) else {
                        break;
                    };
                    stack.push(hv);
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    if let Some(bv) =
                        self.resolve_bound_value_of_slice(mod_id, fn_id, idx..(idx + 1), h_env)
                    {
                        let Some(hv) = self.bound_value_to_hoist_val(
                            summaries,
                            mod_id,
                            fn_id,
                            idx,
                            &bv,
                            h_env,
                            expected_kind,
                        ) else {
                            break;
                        };
                        stack.push(hv);
                    } else if let Some(sym) =
                        self.prog.resolve_fn_closure_symbol(mod_id, fn_id, *cv)
                    {
                        match sym {
                            ResolvedSymbol::Helper(hid) => {
                                let Some(hs) = summaries.helpers.get(hid) else {
                                    break;
                                };
                                if !hs.is_pure || !hs.is_total_for_handler_hoist {
                                    break;
                                }
                                let Some(rsk) = hs.return_scalar_kind else {
                                    break;
                                };
                                let sk = match rsk {
                                    HelperScalarKind::Number => FlatScalarKind::Number,
                                    HelperScalarKind::Boolean => FlatScalarKind::Boolean,
                                    HelperScalarKind::String => FlatScalarKind::String,
                                };
                                stack.push(HandlerHoistVal::PureHelper(sk));
                            }
                            ResolvedSymbol::Intrinsic(ik)
                                if matches!(
                                    ik,
                                    IntrinsicKind::Count
                                        | IntrinsicKind::Sum
                                        | IntrinsicKind::Min
                                        | IntrinsicKind::Max
                                        | IntrinsicKind::Includes
                                        | IntrinsicKind::IndexOf
                                        | IntrinsicKind::Some
                                        | IntrinsicKind::Every
                                        | IntrinsicKind::FindIndex
                                        | IntrinsicKind::Reduce
                                ) =>
                            {
                                stack.push(HandlerHoistVal::BorrowIntrinsic(ik));
                            }
                            ResolvedSymbol::Const(cid) => {
                                let cmeta = &self.prog.consts[cid];
                                if !cmeta.is_const_decl {
                                    break;
                                }
                                let Some(ref init_r) = cmeta.init_ops else {
                                    break;
                                };
                                let empty_env = ViewEnv::default();
                                if let Some(n) = self.try_eval_static_number_range(
                                    cmeta.module_id,
                                    0,
                                    init_r.clone(),
                                    &empty_env,
                                    0,
                                ) {
                                    let _ = n;
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Number,
                                        touches_view: false,
                                    });
                                } else if let Some(BoundValue::ConstStr(_)) = self
                                    .resolve_bound_value_of_slice(
                                        cmeta.module_id,
                                        0,
                                        init_r.clone(),
                                        &empty_env,
                                    )
                                {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::String,
                                        touches_view: false,
                                    });
                                } else if let Some(BoundValue::ConstBool(_)) = self
                                    .resolve_bound_value_of_slice(
                                        cmeta.module_id,
                                        0,
                                        init_r.clone(),
                                        &empty_env,
                                    )
                                {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Boolean,
                                        touches_view: false,
                                    });
                                } else {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    } else if let Some(g) = self.prog.resolve_fn_global_name(mod_id, fn_id, *cv)
                        && matches!(g.as_str(), "Math" | "Number" | "String" | "Boolean")
                    {
                        stack.push(HandlerHoistVal::GlobalObj(g));
                    } else {
                        break;
                    }
                }
                IrOp::Bytecode(Instruction::GetVar(gv) | Instruction::GetVarUndef(gv)) => {
                    if let Some(g) = self.prog.resolve_fn_global_name(mod_id, fn_id, *gv)
                        && matches!(g.as_str(), "Math" | "Number" | "String" | "Boolean")
                    {
                        stack.push(HandlerHoistVal::GlobalObj(g));
                    } else {
                        break;
                    }
                }
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    let Some(fname) = ir_const_string(func, *kc) else {
                        break;
                    };
                    let Some(base) = stack.pop() else {
                        break;
                    };
                    match base {
                        HandlerHoistVal::Props(pmap) => {
                            let bv = pmap
                                .get(&fname)
                                .cloned()
                                .unwrap_or(BoundValue::ConstUndefined);
                            let Some(hv) = self.bound_value_to_hoist_val(
                                summaries,
                                mod_id,
                                fn_id,
                                idx,
                                &bv,
                                h_env,
                                expected_kind,
                            ) else {
                                break;
                            };
                            stack.push(hv);
                        }
                        HandlerHoistVal::Model { ty, touches_view } => match ty {
                            ModelType::Array(_) if fname == "length" => {
                                stack.push(HandlerHoistVal::Scalar {
                                    kind: FlatScalarKind::Number,
                                    touches_view,
                                });
                            }
                            ModelType::Struct(_) | ModelType::DiscriminatedUnion { .. } => {
                                let Some(next_ty) = self.layout.resolve_single_field(&ty, &fname)
                                else {
                                    break;
                                };
                                match next_ty {
                                    ModelType::Number => stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Number,
                                        touches_view,
                                    }),
                                    ModelType::Boolean => stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Boolean,
                                        touches_view,
                                    }),
                                    ModelType::String | ModelType::StringEnum(_) => {
                                        stack.push(HandlerHoistVal::Scalar {
                                            kind: FlatScalarKind::String,
                                            touches_view,
                                        });
                                    }
                                    other => stack.push(HandlerHoistVal::Model {
                                        ty: other,
                                        touches_view,
                                    }),
                                }
                            }
                            ModelType::Shared | ModelType::PermissivePlain if fname == "length" => {
                                stack.push(HandlerHoistVal::Scalar {
                                    kind: FlatScalarKind::Number,
                                    touches_view,
                                });
                            }
                            _ => break,
                        },
                        HandlerHoistVal::Scalar {
                            kind: FlatScalarKind::String,
                            touches_view,
                        } if fname == "length" => {
                            stack.push(HandlerHoistVal::Scalar {
                                kind: FlatScalarKind::Number,
                                touches_view,
                            });
                        }
                        HandlerHoistVal::PreambleVal { touches_view, .. } => {
                            if fname == "length" {
                                stack.push(HandlerHoistVal::Scalar {
                                    kind: FlatScalarKind::Number,
                                    touches_view,
                                });
                            } else {
                                stack.push(HandlerHoistVal::PreambleVal {
                                    kind: expected_kind.unwrap_or(FlatScalarKind::Number),
                                    touches_view,
                                });
                            }
                        }
                        _ => break,
                    }
                }
                IrOp::Bytecode(Instruction::GetField2(kc)) => {
                    let Some(fname) = ir_const_string(func, *kc) else {
                        break;
                    };
                    if !is_pure_total_method_name(&fname) {
                        break;
                    }
                    let ok_recv = matches!(
                        stack.last(),
                        Some(
                            HandlerHoistVal::GlobalObj(_)
                                | HandlerHoistVal::Scalar {
                                    kind: FlatScalarKind::String,
                                    ..
                                }
                                | HandlerHoistVal::Model {
                                    ty: ModelType::Shared | ModelType::PermissivePlain,
                                    ..
                                }
                                | HandlerHoistVal::PreambleVal { .. }
                        )
                    );
                    if !ok_recv {
                        break;
                    }
                    stack.push(HandlerHoistVal::MethodName(fname));
                }
                IrOp::Bytecode(Instruction::CallMethod(argc_u16)) => {
                    let argc = usize::from(*argc_u16);
                    if stack.len() < argc + 2 {
                        break;
                    }
                    let mut args = Vec::with_capacity(argc);
                    let mut args_tv = false;
                    let mut args_ok = true;
                    for _ in 0..argc {
                        match stack.pop().unwrap() {
                            HandlerHoistVal::Scalar { kind, touches_view }
                            | HandlerHoistVal::PreambleVal { kind, touches_view } => {
                                args_tv |= touches_view;
                                args.push(kind);
                            }
                            _ => {
                                args_ok = false;
                                break;
                            }
                        }
                    }
                    if !args_ok {
                        break;
                    }
                    args.reverse();
                    let Some(HandlerHoistVal::MethodName(mname)) = stack.pop() else {
                        break;
                    };
                    let Some(recv) = stack.pop() else {
                        break;
                    };
                    match recv {
                        HandlerHoistVal::GlobalObj(g) if g == "Math" => {
                            stack.push(HandlerHoistVal::Scalar {
                                kind: FlatScalarKind::Number,
                                touches_view: args_tv,
                            });
                        }
                        HandlerHoistVal::GlobalObj(g)
                            if g == "Number"
                                && argc == 1
                                && matches!(
                                    mname.as_str(),
                                    "isFinite" | "isInteger" | "isNaN" | "isSafeInteger"
                                ) =>
                        {
                            stack.push(HandlerHoistVal::Scalar {
                                kind: FlatScalarKind::Boolean,
                                touches_view: args_tv,
                            });
                        }
                        HandlerHoistVal::Scalar {
                            kind: FlatScalarKind::String,
                            touches_view: rtv,
                        }
                        | HandlerHoistVal::PreambleVal {
                            kind: FlatScalarKind::String,
                            touches_view: rtv,
                        } => {
                            let tv = rtv || args_tv;
                            match mname.as_str() {
                                "trim" | "trimStart" | "trimEnd" | "toLowerCase"
                                | "toUpperCase"
                                    if argc == 0 =>
                                {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::String,
                                        touches_view: tv,
                                    });
                                }
                                "slice" | "substring" if (1..=2).contains(&argc) => {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::String,
                                        touches_view: tv,
                                    });
                                }
                                "charAt" if argc <= 1 => {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::String,
                                        touches_view: tv,
                                    });
                                }
                                "charCodeAt" if argc <= 1 => {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Number,
                                        touches_view: tv,
                                    });
                                }
                                "includes" | "startsWith" | "endsWith"
                                    if (1..=2).contains(&argc)
                                        && args.first() == Some(&FlatScalarKind::String) =>
                                {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Boolean,
                                        touches_view: tv,
                                    });
                                }
                                "indexOf" | "lastIndexOf"
                                    if (1..=2).contains(&argc)
                                        && args.first() == Some(&FlatScalarKind::String) =>
                                {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Number,
                                        touches_view: tv,
                                    });
                                }
                                _ => break,
                            }
                        }
                        HandlerHoistVal::Model {
                            ty: ModelType::Shared | ModelType::PermissivePlain,
                            touches_view: rtv,
                        } => match mname.as_str() {
                            "includes" if (1..=2).contains(&argc) => {
                                stack.push(HandlerHoistVal::Scalar {
                                    kind: FlatScalarKind::Boolean,
                                    touches_view: rtv || args_tv,
                                });
                            }
                            "indexOf" | "lastIndexOf" if (1..=2).contains(&argc) => {
                                stack.push(HandlerHoistVal::Scalar {
                                    kind: FlatScalarKind::Number,
                                    touches_view: rtv || args_tv,
                                });
                            }
                            _ => break,
                        },
                        _ => break,
                    }
                }
                IrOp::Bytecode(Instruction::Call(argc_u16)) => {
                    let argc = usize::from(*argc_u16);
                    if stack.len() < argc + 1 {
                        break;
                    }
                    let mut args = Vec::with_capacity(argc);
                    for _ in 0..argc {
                        args.push(stack.pop().unwrap());
                    }
                    args.reverse();
                    let callee = stack.pop().unwrap();
                    match callee {
                        HandlerHoistVal::PureHelper(ret_sk) => {
                            let mut tv = false;
                            let ok = args.iter().all(|a| match a {
                                HandlerHoistVal::Scalar { touches_view, .. }
                                | HandlerHoistVal::NullOrUndef { touches_view }
                                | HandlerHoistVal::Model { touches_view, .. }
                                | HandlerHoistVal::PreambleVal { touches_view, .. } => {
                                    tv |= *touches_view;
                                    true
                                }
                                _ => false,
                            });
                            if !ok {
                                break;
                            }
                            stack.push(HandlerHoistVal::Scalar {
                                kind: ret_sk,
                                touches_view: tv,
                            });
                        }
                        HandlerHoistVal::GlobalObj(g) if argc == 1 => {
                            let Some(tv) = args[0].scalar_or_null_touches_view() else {
                                break;
                            };
                            let sk = match g.as_str() {
                                "Number" => FlatScalarKind::Number,
                                "String" => FlatScalarKind::String,
                                "Boolean" => FlatScalarKind::Boolean,
                                _ => break,
                            };
                            stack.push(HandlerHoistVal::Scalar {
                                kind: sk,
                                touches_view: tv,
                            });
                        }
                        HandlerHoistVal::BorrowIntrinsic(ik) => {
                            let Some(HandlerHoistVal::Model {
                                ty: ModelType::Array(_),
                                touches_view: rtv,
                            }) = args.first()
                            else {
                                break;
                            };
                            match ik {
                                IntrinsicKind::Count
                                | IntrinsicKind::Sum
                                | IntrinsicKind::Min
                                | IntrinsicKind::Max
                                    if argc == 1 =>
                                {
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Number,
                                        touches_view: *rtv,
                                    });
                                }
                                IntrinsicKind::Includes if argc == 2 => {
                                    let Some(tv1) = args[1].scalar_or_null_touches_view() else {
                                        break;
                                    };
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Boolean,
                                        touches_view: *rtv || tv1,
                                    });
                                }
                                IntrinsicKind::IndexOf if argc == 2 => {
                                    let Some(tv1) = args[1].scalar_or_null_touches_view() else {
                                        break;
                                    };
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: FlatScalarKind::Number,
                                        touches_view: *rtv || tv1,
                                    });
                                }
                                IntrinsicKind::Count
                                | IntrinsicKind::Sum
                                | IntrinsicKind::Min
                                | IntrinsicKind::Max
                                | IntrinsicKind::Some
                                | IntrinsicKind::Every
                                | IntrinsicKind::FindIndex
                                    if argc == 2 =>
                                {
                                    let HandlerHoistVal::InlineArrow(afid) = args[1] else {
                                        break;
                                    };
                                    if !self.is_inline_arrow_pure_total(mod_id, afid) {
                                        break;
                                    }
                                    let sk =
                                        if matches!(ik, IntrinsicKind::Some | IntrinsicKind::Every)
                                        {
                                            FlatScalarKind::Boolean
                                        } else {
                                            FlatScalarKind::Number
                                        };
                                    stack.push(HandlerHoistVal::Scalar {
                                        kind: sk,
                                        touches_view: true,
                                    });
                                }
                                _ => break,
                            }
                        }
                        _ => break,
                    }
                }
                IrOp::TemplateCall {
                    argument_count,
                    method,
                } => {
                    let pops = *argument_count as usize + usize::from(*method) + 1;
                    if stack.len() < pops {
                        break;
                    }
                    let mut tv = false;
                    let mut ok = true;
                    for k in 0..(*argument_count as usize) {
                        let _ = k;
                        match stack.pop().unwrap() {
                            HandlerHoistVal::Scalar { touches_view, .. }
                            | HandlerHoistVal::NullOrUndef { touches_view }
                            | HandlerHoistVal::PreambleVal { touches_view, .. } => {
                                tv |= touches_view;
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        break;
                    }
                    for _ in 0..(usize::from(*method) + 1) {
                        let _ = stack.pop();
                    }
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::String,
                        touches_view: tv,
                    });
                }
                IrOp::Bytecode(Instruction::Not) => {
                    let Some(v) = stack.pop() else {
                        break;
                    };
                    let Some(tv) = v.any_value_touches_view() else {
                        break;
                    };
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::Boolean,
                        touches_view: tv,
                    });
                }
                IrOp::Bytecode(Instruction::TypeOf) => {
                    let Some(v) = stack.pop() else {
                        break;
                    };
                    let Some(tv) = v.any_value_touches_view() else {
                        break;
                    };
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::String,
                        touches_view: tv,
                    });
                }
                IrOp::Bytecode(Instruction::Neg | Instruction::Plus | Instruction::BitNot) => {
                    let Some(v) = stack.pop() else {
                        break;
                    };
                    let Some(tv) = v.scalar_or_null_touches_view() else {
                        break;
                    };
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::Number,
                        touches_view: tv,
                    });
                }
                IrOp::Bytecode(Instruction::Add) => {
                    if stack.len() < 2 {
                        break;
                    }
                    let rhs = stack.pop().unwrap();
                    let lhs = stack.pop().unwrap();
                    let (Some((lk, ltv)), Some((rk, rtv))) =
                        (lhs.scalar_kind_and_tv(), rhs.scalar_kind_and_tv())
                    else {
                        break;
                    };
                    let sk = if lk == FlatScalarKind::String || rk == FlatScalarKind::String {
                        FlatScalarKind::String
                    } else {
                        FlatScalarKind::Number
                    };
                    stack.push(HandlerHoistVal::Scalar {
                        kind: sk,
                        touches_view: ltv || rtv,
                    });
                }
                IrOp::Bytecode(
                    Instruction::Sub
                    | Instruction::Mul
                    | Instruction::Div
                    | Instruction::Mod
                    | Instruction::Pow
                    | Instruction::BitAnd
                    | Instruction::BitOr
                    | Instruction::BitXor
                    | Instruction::Shl
                    | Instruction::Sar
                    | Instruction::Shr,
                ) => {
                    if stack.len() < 2 {
                        break;
                    }
                    let rhs = stack.pop().unwrap();
                    let lhs = stack.pop().unwrap();
                    let (Some(ltv), Some(rtv)) = (
                        lhs.scalar_or_null_touches_view(),
                        rhs.scalar_or_null_touches_view(),
                    ) else {
                        break;
                    };
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::Number,
                        touches_view: ltv || rtv,
                    });
                }
                IrOp::Bytecode(
                    Instruction::Lt | Instruction::Lte | Instruction::Gt | Instruction::Gte,
                ) => {
                    if stack.len() < 2 {
                        break;
                    }
                    let rhs = stack.pop().unwrap();
                    let lhs = stack.pop().unwrap();
                    let (Some(ltv), Some(rtv)) = (
                        lhs.scalar_or_null_touches_view(),
                        rhs.scalar_or_null_touches_view(),
                    ) else {
                        break;
                    };
                    stack.push(HandlerHoistVal::Scalar {
                        kind: FlatScalarKind::Boolean,
                        touches_view: ltv || rtv,
                    });
                }
                IrOp::Bytecode(
                    Instruction::StrictEq
                    | Instruction::StrictNeq
                    | Instruction::Eq
                    | Instruction::Neq
                    | Instruction::IsUndefinedOrNull,
                ) => {
                    let is_unary = matches!(sop.op, IrOp::Bytecode(Instruction::IsUndefinedOrNull));
                    if is_unary {
                        let Some(v) = stack.pop() else {
                            break;
                        };
                        let Some(tv) = v.any_value_touches_view() else {
                            break;
                        };
                        stack.push(HandlerHoistVal::Scalar {
                            kind: FlatScalarKind::Boolean,
                            touches_view: tv,
                        });
                    } else {
                        if stack.len() < 2 {
                            break;
                        }
                        let rhs = stack.pop().unwrap();
                        let lhs = stack.pop().unwrap();
                        let (Some(ltv), Some(rtv)) =
                            (lhs.any_value_touches_view(), rhs.any_value_touches_view())
                        else {
                            break;
                        };
                        stack.push(HandlerHoistVal::Scalar {
                            kind: FlatScalarKind::Boolean,
                            touches_view: ltv || rtv,
                        });
                    }
                }
                _ => break,
            }

            if stack.len() == 1 {
                match stack[0] {
                    HandlerHoistVal::Scalar {
                        kind,
                        touches_view: true,
                    }
                    | HandlerHoistVal::PreambleVal {
                        kind,
                        touches_view: true,
                    } => {
                        best = Some((idx + 1, kind));
                    }
                    _ => {}
                }
            }
        }

        best
    }
    pub(crate) fn derive_child_closure_env(
        &self,
        mod_id: ModuleId,
        child_fn_id: FunctionId,
        parent_env: &ViewEnv,
    ) -> ViewEnv {
        let mut child_env = ViewEnv {
            scope_id: parent_env.scope_id,
            args: BTreeMap::new(),
            locals: BTreeMap::new(),
            closures: BTreeMap::new(),
            focus_scope_arg: parent_env.focus_scope_arg.clone(),
            focus_grid_cols: parent_env.focus_grid_cols,
            in_handler_closure: parent_env.in_handler_closure,
        };
        let tree = &self.prog.modules[mod_id].tree;
        let parent_fn_id = tree.functions[child_fn_id].parent.map(|p| p.function);
        for (cv_i, cv) in tree.functions[child_fn_id]
            .closure_variables
            .iter()
            .enumerate()
        {
            match cv.source {
                ClosureSource::ParentLocal(ploc) => {
                    if let Some(bv) = parent_env.locals.get(&ploc) {
                        child_env.closures.insert(cv_i as u16, bv.clone());
                    } else if let Some(pfid) = parent_fn_id {
                        // Check if `ploc` is a parameter storage slot of `parent_fn_id`!
                        let param_match = tree.functions[pfid].bindings.iter().find_map(|b| {
                            if b.storage == BindingStorage::Local(ploc) {
                                let bname = tree.names.name(b.name);
                                tree.functions[pfid].parameters.iter().position(|pn| {
                                    pn.is_some_and(|nid| tree.names.name(nid) == bname)
                                })
                            } else {
                                None
                            }
                        });
                        if let Some(pidx) = param_match
                            && let Some(bv) = parent_env.args.get(&(pidx as u16))
                        {
                            child_env.closures.insert(cv_i as u16, bv.clone());
                        }
                    }
                }
                ClosureSource::ParentArgument(parg) => {
                    if let Some(bv) = parent_env.args.get(&parg) {
                        child_env.closures.insert(cv_i as u16, bv.clone());
                    }
                }
                ClosureSource::ParentClosure(pcv) => {
                    if let Some(bv) = parent_env.closures.get(&pcv) {
                        child_env.closures.insert(cv_i as u16, bv.clone());
                    }
                }
                _ => {}
            }
        }
        child_env
    }

    pub(crate) fn bind_function_param_locals(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        env: &mut ViewEnv,
    ) {
        let tree = &self.prog.modules[mod_id].tree;
        let func = &tree.functions[fn_id];
        for (pidx, pname_opt) in func.parameters.iter().enumerate() {
            let Some(bv) = env.args.get(&(pidx as u16)).cloned() else {
                continue;
            };
            if let Some(pnid) = *pname_opt {
                let pname = tree.names.name(pnid);
                for b in &func.bindings {
                    if tree.names.name(b.name) == pname
                        && let BindingStorage::Local(loc) = b.storage
                    {
                        env.locals.insert(loc, bv.clone());
                    }
                }
            }
        }
        // Also handle simple object destructuring in parameter initialization (`({ a, b = def }: Props)`):
        // `GetArg(0); ToObject; (GetField2("a")|GetField("a"); [default]; PutLocal|InitializeLocal(loc_a))+; Drop`
        if let Some(BoundValue::PropsObject(pmap)) = env.args.get(&0).cloned() {
            let init_end = func
                .ops
                .iter()
                .position(|s| matches!(s.op, IrOp::ParameterInitializationEnd))
                .unwrap_or(0);
            self.extract_props_destructuring_bindings(mod_id, fn_id, 0..init_end, &pmap, env);
        }
    }

    /// Match `(GetField2(kc) | GetField(kc)); [Dup; Undefined; StrictEq; IfFalse(has_val); Drop; <default>; has_val:]; PutLocal|InitializeLocal|SetLocal(dst)`
    /// inside `range` when destructuring a `BoundValue::PropsObject(pmap)`!
    pub(crate) fn extract_props_destructuring_bindings(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        pmap: &BTreeMap<String, BoundValue>,
        env: &mut ViewEnv,
    ) {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let mut i = range.start;
        while i < range.end {
            if let IrOp::Bytecode(Instruction::GetField(kc) | Instruction::GetField2(kc)) =
                func.ops[i].op
                && let Some(prop_name) = ir_const_string(func, kc)
            {
                if i + 1 < range.end
                    && let IrOp::Bytecode(
                        Instruction::PutLocal(dst)
                        | Instruction::InitializeLocal(dst)
                        | Instruction::SetLocal(dst),
                    ) = func.ops[i + 1].op
                {
                    let val = pmap
                        .get(&prop_name)
                        .cloned()
                        .unwrap_or(BoundValue::ConstUndefined);
                    env.locals.insert(dst, val);
                    i += 2;
                    continue;
                }
                // Default value pattern: `Dup; Undefined; StrictEq; IfFalse(has_val); Drop; <def_expr>; has_val: InitializeLocal(dst)`
                if i + 5 < range.end
                    && matches!(func.ops[i + 1].op, IrOp::Bytecode(Instruction::Dup))
                    && matches!(func.ops[i + 2].op, IrOp::Bytecode(Instruction::Undefined))
                    && matches!(func.ops[i + 3].op, IrOp::Bytecode(Instruction::StrictEq))
                    && let IrOp::Bytecode(Instruction::IfFalse(has_val_t)) = func.ops[i + 4].op
                    && matches!(func.ops[i + 5].op, IrOp::Bytecode(Instruction::Drop))
                {
                    let hv = has_val_t as usize;
                    if hv > i + 6
                        && hv < range.end
                        && let IrOp::Bytecode(
                            Instruction::PutLocal(dst)
                            | Instruction::InitializeLocal(dst)
                            | Instruction::SetLocal(dst),
                        ) = func.ops[hv].op
                    {
                        let passed = pmap.get(&prop_name).cloned();
                        let val = match passed {
                            Some(bv) if !matches!(bv, BoundValue::ConstUndefined) => bv,
                            _ => BoundValue::CallerExpr {
                                mod_id,
                                fn_id,
                                range: (i + 6)..hv,
                                env: Rc::new(env.clone()),
                            },
                        };
                        env.locals.insert(dst, val);
                        i = hv + 1;
                        continue;
                    }
                }
            }
            i += 1;
        }
        // When a function has parameter defaults (`({ label, tone = "default", style })`),
        // QuickJS allocates separate parameter-scope locals and copies them into body-scope locals
        // (`parameter_pattern_bindings`). Mirror each bound prop onto its body local!
        for pb in &func.parameter_pattern_bindings {
            if let Some(body_loc) = pb.body_local
                && let Some(bv) = env.locals.get(&pb.parameter_local).cloned()
            {
                env.locals.insert(body_loc, bv);
            }
        }
    }

    pub(crate) fn find_safe_preamble_end(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start: usize,
        limit: usize,
    ) -> usize {
        let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
        let mut internal_jumps: Vec<(usize, usize)> = Vec::new();
        for idx in start..limit {
            if let IrOp::Bytecode(
                Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
            ) = ops[idx].op
            {
                let tu = t as usize;
                if tu >= limit {
                    // Back up to jump-closed statement boundary (depth 0) before this branch!
                    let mut p = idx;
                    while p > start {
                        let crossed = internal_jumps.iter().any(|&(lo, hi)| lo < p && p < hi);
                        if !crossed
                            && matches!(
                                ops[p - 1].op,
                                IrOp::Bytecode(
                                    Instruction::Drop
                                        | Instruction::PutLocal(_)
                                        | Instruction::InitializeLocal(_)
                                        | Instruction::Goto(_)
                                )
                            )
                        {
                            return p;
                        }
                        p -= 1;
                    }
                    return start;
                }
                internal_jumps.push((idx.min(tu), (idx + 1).max(tu)));
            }
        }
        limit
    }

    pub(crate) fn resolve_jsx_tag_symbol(
        &self,
        mod_id: ModuleId,
        tag: &str,
    ) -> Option<ResolvedSymbol> {
        let m = &self.prog.modules[mod_id];
        if let Some((ns, member)) = tag.split_once('.')
            && let Some(ResolvedSymbol::Namespace(ns_mid)) = m.value_symbols.get(ns)
        {
            return self.prog.modules[*ns_mid]
                .value_exports
                .get(member)
                .copied();
        }
        if let Some(sym) = m.value_symbols.get(tag).copied() {
            return Some(sym);
        }
        // Built-in host/region intrinsic fallback by exact tag name
        IntrinsicKind::from_framework_export("/__perceus_ui__/index.ts", tag)
            .map(ResolvedSymbol::Intrinsic)
    }

    pub(crate) fn attr_is_statically_truthy(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        val: &FrontEndJsxAttrValue,
        env: &ViewEnv,
    ) -> bool {
        match val {
            FrontEndJsxAttrValue::BoolShorthand => true,
            FrontEndJsxAttrValue::String { value, .. } => !value.is_empty(),
            FrontEndJsxAttrValue::Expr {
                mark_expr_id: Some(eid),
                ..
            } => {
                if let Some(r) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                    &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                    *eid,
                ) {
                    let tr = self.trim_ir_range(mod_id, owner_fn, r);
                    self.try_eval_static_bool(mod_id, owner_fn, tr, env)
                        .unwrap_or(false)
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    pub(crate) fn trim_ir_range(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        mut range: Range<usize>,
    ) -> Range<usize> {
        let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
        while range.start < range.end
            && matches!(
                ops[range.start].op,
                IrOp::UiMark(_)
                    | IrOp::EnterScope(_)
                    | IrOp::LeaveScope(_)
                    | IrOp::ParameterInitializationEnd
                    | IrOp::Bytecode(Instruction::SetLocalUninitialized(_))
            )
        {
            range.start += 1;
        }
        while range.end > range.start
            && matches!(
                ops[range.end - 1].op,
                IrOp::UiMark(_)
                    | IrOp::EnterScope(_)
                    | IrOp::LeaveScope(_)
                    | IrOp::ParameterInitializationEnd
                    | IrOp::Bytecode(
                        Instruction::SetLocalUninitialized(_) | Instruction::SetName(_)
                    )
            )
        {
            range.end -= 1;
        }
        range
    }

    pub(crate) fn extract_children_slot_payload(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        children: &[FrontEndJsxChild],
        env: &ViewEnv,
    ) -> Option<SlotPayload> {
        if children.is_empty() {
            return None;
        }
        if children.len() == 1 {
            match &children[0] {
                FrontEndJsxChild::Element(cid) => {
                    return Some(SlotPayload::JsxNode {
                        mod_id,
                        owner_fn,
                        node_id: *cid,
                        env: Rc::new(env.clone()),
                    });
                }
                FrontEndJsxChild::Expr {
                    mark_expr_id: Some(eid),
                    ..
                } => {
                    if let Some(raw) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                        &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                        *eid,
                    ) {
                        let r = self.trim_ir_range(mod_id, owner_fn, raw);
                        let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
                        if r.len() == 1
                            && let IrOp::MakeClosure(c_idx) = func.ops[r.start].op
                            && let Some(IrConstant::Child(cfid)) =
                                func.constants.get(c_idx as usize)
                        {
                            return Some(SlotPayload::RenderArrow {
                                mod_id,
                                arrow_fn_id: *cfid,
                                env: Rc::new(env.clone()),
                            });
                        }
                        if let Some(BoundValue::SlotTemplate(pl)) =
                            self.resolve_bound_value_of_slice(mod_id, owner_fn, r, env)
                        {
                            return Some(pl);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(SlotPayload::JsxChildren {
            mod_id,
            owner_fn,
            children: children.to_vec(),
            env: Rc::new(env.clone()),
        })
    }

    pub(crate) fn extract_attr_slot_payload(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        val: &FrontEndJsxAttrValue,
        env: &ViewEnv,
    ) -> Option<SlotPayload> {
        match val {
            FrontEndJsxAttrValue::Jsx(cid) => Some(SlotPayload::JsxNode {
                mod_id,
                owner_fn,
                node_id: *cid,
                env: Rc::new(env.clone()),
            }),
            FrontEndJsxAttrValue::Expr {
                mark_expr_id: Some(eid),
                ..
            } => {
                let raw = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                    &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                    *eid,
                )?;
                let r = self.trim_ir_range(mod_id, owner_fn, raw);
                if let Some(BoundValue::SlotTemplate(pl)) =
                    self.resolve_bound_value_of_slice(mod_id, owner_fn, r.clone(), env)
                {
                    return Some(pl);
                }
                let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
                if r.len() == 1 {
                    match func.ops[r.start].op {
                        IrOp::UiJsx(jid) => {
                            return Some(SlotPayload::JsxNode {
                                mod_id,
                                owner_fn,
                                node_id: jid as usize,
                                env: Rc::new(env.clone()),
                            });
                        }
                        IrOp::MakeClosure(c_idx) => {
                            if let Some(IrConstant::Child(cfid)) =
                                func.constants.get(c_idx as usize)
                            {
                                return Some(SlotPayload::RenderArrow {
                                    mod_id,
                                    arrow_fn_id: *cfid,
                                    env: Rc::new(env.clone()),
                                });
                            }
                        }
                        _ => {}
                    }
                }
                if !r.is_empty()
                    && let IrOp::UiJsx(jid) = func.ops[r.end - 1].op
                {
                    return Some(SlotPayload::JsxNode {
                        mod_id,
                        owner_fn,
                        node_id: jid as usize,
                        env: Rc::new(env.clone()),
                    });
                }
                None
            }
            _ => None,
        }
    }

    pub(crate) fn extract_inline_arrow(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        val: &FrontEndJsxAttrValue,
    ) -> Option<(ModuleId, FunctionId)> {
        let FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(eid),
            ..
        } = val
        else {
            return None;
        };
        let raw = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
            &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
            *eid,
        )?;
        let r = self.trim_ir_range(mod_id, owner_fn, raw);
        let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
        if r.len() == 1
            && let IrOp::MakeClosure(c_idx) = func.ops[r.start].op
            && let Some(IrConstant::Child(cfid)) = func.constants.get(c_idx as usize)
        {
            Some((mod_id, *cfid))
        } else {
            None
        }
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn analyze_for_key_attr(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        key_attr: Option<&FrontEndJsxAttrValue>,
        elem_ty: Option<&ModelType>,
        env: &ViewEnv,
    ) -> (Option<(ModuleId, FunctionId)>, Option<(String, bool)>, bool) {
        let Some(ka) = key_attr else {
            return (None, None, false);
        };
        let Some((km, kf)) = self.extract_inline_arrow(mod_id, owner_fn, ka) else {
            return (None, None, false);
        };
        // Follow `(item, idx) => props.key(...)` callback forwarding (e.g. `VirtualList`!) to inspect the underlying key arrow!
        let (insp_m, insp_f) = {
            let sub_env = self.derive_child_closure_env(km, kf, env);
            let func = &self.prog.modules[km].tree.functions[kf];
            let mut forwarded = None;
            for (idx, sop) in func.ops.iter().enumerate() {
                if let IrOp::Bytecode(Instruction::GetField2(kc)) = sop.op
                    && idx > 0
                    && let Some(pname) = ir_const_string(func, kc)
                    && let Some(BoundValue::PropsObject(pmap)) =
                        self.resolve_bound_value_of_slice(km, kf, (idx - 1)..idx, &sub_env)
                {
                    match pmap.get(&pname) {
                        Some(BoundValue::CallbackArrow {
                            mod_id: cm,
                            arrow_fn_id: cf,
                            ..
                        })
                        | Some(BoundValue::SlotTemplate(SlotPayload::RenderArrow {
                            mod_id: cm,
                            arrow_fn_id: cf,
                            ..
                        })) => {
                            forwarded = Some((*cm, *cf));
                            break;
                        }
                        _ => {}
                    }
                }
            }
            forwarded.unwrap_or((km, kf))
        };
        // Check if arrow body is `(it) => it.<field>` (`GetLocal(p0)|GetArg(0); GetField(kc); Return`)
        let func = &self.prog.modules[insp_m].tree.functions[insp_f];
        let mut key_field_name = None;
        for (idx, sop) in func.ops.iter().enumerate() {
            if let IrOp::Bytecode(Instruction::GetField(kc)) = sop.op
                && idx + 1 < func.ops.len()
                && matches!(func.ops[idx + 1].op, IrOp::Bytecode(Instruction::Return))
            {
                key_field_name = ir_const_string(func, kc);
                break;
            }
        }
        let is_str = if let Some(ref kfn) = key_field_name
            && let Some(et) = elem_ty
        {
            matches!(
                self.layout.resolve_single_field(et, kfn),
                Some(ModelType::String | ModelType::StringEnum(_))
            )
        } else if elem_ty.is_none() {
            // Non-model `Shared<T[]>` / derived / prop arrays (`Tabs`, `D18` `<For each={derived}>`)
            // may return either `string` or `number` keys; stringifying keys handles both injectively!
            true
        } else {
            // Check if arrow contains string concatenation or template call
            func.ops.iter().any(|s| {
                matches!(s.op, IrOp::TemplateCall { .. })
                    || matches!(s.op, IrOp::PushConstant(c) if ir_const_string(func, c).is_some())
            }) && key_field_name.is_none()
        };
        let kf_info = key_field_name.map(|n| (n, is_str));
        (Some((km, kf)), kf_info, is_str)
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn try_unwrap_simple_select(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
    ) -> Option<(Range<usize>, Option<(ModuleId, FunctionId)>)> {
        // If `range` is a single `GetLocal(l)` bound to a `CallerExpr` of `select(...)`, unwrap that too!
        if let Some(BoundValue::CallerExpr {
            mod_id: cm,
            fn_id: cf,
            range: cr,
            ..
        }) = self.resolve_bound_value_of_slice(mod_id, owner_fn, range.clone(), env)
            && (cm != mod_id || cf != owner_fn || cr != range)
        {
            return self.try_unwrap_simple_select(cm, cf, cr, env);
        }

        let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
        let ops = &func.ops;
        if range.len() < 3 {
            return None;
        }
        let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[range.start].op
        else {
            return None;
        };
        if self.prog.resolve_fn_closure_symbol(mod_id, owner_fn, cv)
            != Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Select))
        {
            return None;
        }
        let IrOp::Bytecode(Instruction::Call(argc_u16)) = ops[range.end - 1].op else {
            return None;
        };
        let argc = usize::from(argc_u16);
        let arg_slices = split_balanced_arg_slices(ops, (range.start + 1)..(range.end - 1), argc)?;
        if argc == 1 {
            return Some((arg_slices[0].clone(), None));
        }
        if argc == 2 {
            // Check if arg 1 is `{ where: (it, idx) => ... }` with NO `sortBy`/`offset`/`limit`!
            let opt_r = self.trim_ir_range(mod_id, owner_fn, arg_slices[1].clone());
            let filtered: Vec<&IrOp> = ops[opt_r]
                .iter()
                .map(|s| &s.op)
                .filter(|op| {
                    !matches!(
                        op,
                        IrOp::UiMark(_)
                            | IrOp::EnterScope(_)
                            | IrOp::LeaveScope(_)
                            | IrOp::Bytecode(
                                Instruction::SetName(_) | Instruction::SetNameComputed
                            )
                    )
                })
                .collect();
            if filtered.len() == 3
                && matches!(filtered[0], IrOp::Bytecode(Instruction::Object))
                && let IrOp::MakeClosure(mc) = *filtered[1]
                && let IrOp::Bytecode(Instruction::DefineField(kc)) = *filtered[2]
                && ir_const_string(func, kc).as_deref() == Some("where")
                && let Some(IrConstant::Child(wfid)) = func.constants.get(mc as usize)
            {
                return Some((arg_slices[0].clone(), Some((mod_id, *wfid))));
            }
        }
        None
    }

    pub(crate) fn match_logical_and_jsx(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        range: Range<usize>,
    ) -> Option<(Range<usize>, usize)> {
        let ops = &self.prog.modules[mod_id].tree.functions[owner_fn].ops;
        for idx in range.start..range.end.saturating_sub(3) {
            if matches!(ops[idx].op, IrOp::Bytecode(Instruction::Dup))
                && let IrOp::Bytecode(Instruction::IfFalse(t)) = ops[idx + 1].op
                && (t as usize) == range.end
                && matches!(ops[idx + 2].op, IrOp::Bytecode(Instruction::Drop))
                && let IrOp::UiJsx(jid) = ops[range.end - 1].op
            {
                return Some((range.start..idx, jid as usize));
            }
        }
        None
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn match_ternary_jsx_chain(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
    ) -> Option<(
        Vec<(Range<usize>, Option<SlotPayload>)>,
        Option<SlotPayload>,
    )> {
        let ops = &self.prog.modules[mod_id].tree.functions[owner_fn].ops;
        let mut arms = Vec::new();
        let mut cur = range;
        loop {
            let mut split: Option<(Range<usize>, Option<SlotPayload>, Range<usize>)> = None;
            for idx in cur.start..cur.end {
                if let IrOp::Bytecode(Instruction::IfFalse(else_t)) = ops[idx].op {
                    let else_pc = else_t as usize;
                    if else_pc > idx + 1
                        && else_pc < cur.end
                        && let IrOp::Bytecode(Instruction::Goto(end_t)) = ops[else_pc - 1].op
                        && (end_t as usize) == cur.end
                    {
                        let then_r = self.trim_ir_range(mod_id, owner_fn, (idx + 1)..(else_pc - 1));
                        let else_r = self.trim_ir_range(mod_id, owner_fn, else_pc..cur.end);
                        if let Some(then_pl) =
                            self.slice_to_jsx_branch_payload(mod_id, owner_fn, then_r, env)
                        {
                            split = Some((cur.start..idx, then_pl, else_r));
                            break;
                        }
                    }
                }
            }
            if let Some((cond_r, then_pl, rest_r)) = split {
                arms.push((cond_r, then_pl));
                cur = rest_r;
            } else {
                break;
            }
        }
        if arms.is_empty() {
            return None;
        }
        let tail_pl = self.slice_to_jsx_branch_payload(mod_id, owner_fn, cur, env)?;
        Some((arms, tail_pl))
    }

    pub(crate) fn slice_to_jsx_branch_payload(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
    ) -> Option<Option<SlotPayload>> {
        if range.is_empty() {
            return Some(None);
        }
        let ops = &self.prog.modules[mod_id].tree.functions[owner_fn].ops;
        if range.len() == 1
            && matches!(
                ops[range.start].op,
                IrOp::Bytecode(Instruction::Null | Instruction::Undefined | Instruction::PushFalse)
            )
        {
            return Some(None);
        }
        if let Some(BoundValue::SlotTemplate(pl)) =
            self.resolve_bound_value_of_slice(mod_id, owner_fn, range.clone(), env)
        {
            return Some(Some(pl));
        }
        if matches!(
            self.resolve_bound_value_of_slice(mod_id, owner_fn, range.clone(), env),
            Some(BoundValue::ConstUndefined)
        ) {
            return Some(None);
        }
        if let IrOp::UiJsx(jid) = ops[range.end - 1].op {
            return Some(Some(SlotPayload::JsxNode {
                mod_id,
                owner_fn,
                node_id: jid as usize,
                env: Rc::new(env.clone()),
            }));
        }
        None
    }

    pub(crate) fn attr_value_to_bound_value(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        attr_name: &str,
        val: &FrontEndJsxAttrValue,
        env: &ViewEnv,
    ) -> BoundValue {
        match val {
            FrontEndJsxAttrValue::BoolShorthand => BoundValue::ConstBool(true),
            FrontEndJsxAttrValue::String { value, .. } => BoundValue::ConstStr(value.clone()),
            FrontEndJsxAttrValue::Jsx(cid) => BoundValue::SlotTemplate(SlotPayload::JsxNode {
                mod_id,
                owner_fn,
                node_id: *cid,
                env: Rc::new(env.clone()),
            }),
            FrontEndJsxAttrValue::Expr {
                mark_expr_id: Some(eid),
                ..
            } => {
                let Some(raw) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                    &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                    *eid,
                ) else {
                    return BoundValue::ConstUndefined;
                };
                let r = self.trim_ir_range(mod_id, owner_fn, raw);
                if let Some(bv) =
                    self.resolve_bound_value_of_slice(mod_id, owner_fn, r.clone(), env)
                {
                    return bv;
                }
                let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
                if !r.is_empty()
                    && let IrOp::UiJsx(cid) = func.ops[r.end - 1].op
                    && !func.ops[r.start..(r.end - 1)].iter().any(|s| {
                        matches!(
                            s.op,
                            IrOp::Bytecode(
                                Instruction::Goto(t)
                                    | Instruction::IfFalse(t)
                                    | Instruction::IfTrue(t)
                            ) if (t as usize) >= r.end
                        )
                    })
                {
                    return BoundValue::SlotTemplate(SlotPayload::JsxNode {
                        mod_id,
                        owner_fn,
                        node_id: cid as usize,
                        env: Rc::new(env.clone()),
                    });
                }
                if r.len() == 1
                    && let IrOp::MakeClosure(c_idx) = func.ops[r.start].op
                    && let Some(IrConstant::Child(cfid)) = func.constants.get(c_idx as usize)
                {
                    if attr_name.starts_with("on") {
                        return BoundValue::CallbackArrow {
                            mod_id,
                            arrow_fn_id: *cfid,
                            env: Rc::new(env.clone()),
                        };
                    }
                    return BoundValue::SlotTemplate(SlotPayload::RenderArrow {
                        mod_id,
                        arrow_fn_id: *cfid,
                        env: Rc::new(env.clone()),
                    });
                }
                BoundValue::CallerExpr {
                    mod_id,
                    fn_id: owner_fn,
                    range: r,
                    env: Rc::new(env.clone()),
                }
            }
            FrontEndJsxAttrValue::Expr { .. } => BoundValue::ConstUndefined,
        }
    }

    pub(crate) fn resolve_bound_value_of_slice(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
    ) -> Option<BoundValue> {
        let r = self.trim_ir_range(mod_id, fn_id, range);
        if r.is_empty() {
            return None;
        }
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;

        if r.len() == 1 {
            match ops[r.start].op {
                IrOp::Bytecode(Instruction::GetArg(a)) => return env.args.get(&a).cloned(),
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    return env.locals.get(&l).cloned();
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    if let Some(bv) = env.closures.get(&cv) {
                        return Some(bv.clone());
                    }
                }
                IrOp::Bytecode(Instruction::PushI32(n)) => {
                    return Some(BoundValue::ConstNum(f64::from(n)));
                }
                IrOp::Bytecode(Instruction::PushTrue) => return Some(BoundValue::ConstBool(true)),
                IrOp::Bytecode(Instruction::PushFalse) => {
                    return Some(BoundValue::ConstBool(false));
                }
                IrOp::Bytecode(Instruction::Undefined | Instruction::Null) => {
                    return Some(BoundValue::ConstUndefined);
                }
                IrOp::PushConstant(c) => match func.constants.get(c as usize)? {
                    IrConstant::Primitive(PrimitiveValue::String(s))
                    | IrConstant::AtomString(s) => {
                        return Some(BoundValue::ConstStr(s.to_utf8_lossy()));
                    }
                    IrConstant::Primitive(PrimitiveValue::Float(f)) => {
                        return Some(BoundValue::ConstNum(*f));
                    }
                    IrConstant::Primitive(PrimitiveValue::Int(n)) => {
                        return Some(BoundValue::ConstNum(f64::from(*n)));
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        // Field chain `base.f0.f1` (`<base>; GetField(f0); ...`)
        if let IrOp::Bytecode(Instruction::GetField(kc)) = ops[r.end - 1].op
            && let Some(fname) = ir_const_string(func, kc)
            && let Some(base_bv) =
                self.resolve_bound_value_of_slice(mod_id, fn_id, r.start..(r.end - 1), env)
        {
            match base_bv {
                BoundValue::PropsObject(pmap) => {
                    return Some(
                        pmap.get(&fname)
                            .cloned()
                            .unwrap_or(BoundValue::ConstUndefined),
                    );
                }
                BoundValue::ModelPath { steps, ty, .. } => {
                    if fname == "length" && matches!(ty, Some(ModelType::Array(_))) {
                        return None;
                    }
                    let next_ty = ty
                        .as_ref()
                        .and_then(|t| self.layout.resolve_single_field(t, &fname));
                    let mut nsteps = steps;
                    nsteps.push(ModelAccessStep::Field(fname));
                    return Some(BoundValue::ModelPath {
                        steps: nsteps,
                        ty: next_ty,
                        key_field: None,
                    });
                }
                _ => {}
            }
        }

        // `entries[entries.length - 1]` (`<entries>; Dup; GetField("length"); PushI32(1); Sub; GetArrayEl`
        // or `const len = entries.length; entries[len - 1]`)
        if matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::GetArrayEl))
            && r.len() >= 4
            && matches!(ops[r.end - 2].op, IrOp::Bytecode(Instruction::Sub))
            && matches!(ops[r.end - 3].op, IrOp::Bytecode(Instruction::PushI32(1)))
        {
            // Find the array base before index expression
            for split_at in (r.start + 1)..(r.end - 3) {
                if let Some(BoundValue::ModelPath { steps, ty, .. }) =
                    self.resolve_bound_value_of_slice(mod_id, fn_id, r.start..split_at, env)
                    && let Some(ModelType::Array(inner)) = ty
                {
                    let mut nsteps = steps;
                    nsteps.push(ModelAccessStep::ArrayLast);
                    return Some(BoundValue::ModelPath {
                        steps: nsteps,
                        ty: Some(*inner),
                        key_field: None,
                    });
                }
            }
        }

        None
    }

    pub(crate) fn try_eval_static_number_range(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
        depth: usize,
    ) -> Option<f64> {
        if depth >= 8 {
            return None;
        }
        let r = self.trim_ir_range(mod_id, fn_id, range);
        if r.is_empty() {
            return None;
        }
        match self.resolve_bound_value_of_slice(mod_id, fn_id, r.clone(), env) {
            Some(BoundValue::ConstNum(n)) => return Some(n),
            Some(BoundValue::CallerExpr {
                mod_id: cm,
                fn_id: cf,
                range: cr,
                env: ce,
            }) => {
                return self.try_eval_static_number_range(cm, cf, cr, &ce, depth + 1);
            }
            _ => {}
        }
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;

        // Nullish coalescing `a ?? b`: `<a>; Dup; IsUndefinedOrNull; IfFalse(end); Drop; <b>`
        for idx in r.start..r.end.saturating_sub(4) {
            if matches!(ops[idx].op, IrOp::Bytecode(Instruction::Dup))
                && matches!(
                    ops[idx + 1].op,
                    IrOp::Bytecode(Instruction::IsUndefinedOrNull)
                )
                && let IrOp::Bytecode(Instruction::IfFalse(end_t)) = ops[idx + 2].op
                && (end_t as usize) == r.end
                && matches!(ops[idx + 3].op, IrOp::Bytecode(Instruction::Drop))
            {
                let lhs_r = r.start..idx;
                let rhs_r = (idx + 4)..r.end;
                if matches!(
                    self.resolve_bound_value_of_slice(mod_id, fn_id, lhs_r.clone(), env),
                    Some(BoundValue::ConstUndefined)
                ) {
                    return self.try_eval_static_number_range(mod_id, fn_id, rhs_r, env, depth + 1);
                }
                if let Some(n) =
                    self.try_eval_static_number_range(mod_id, fn_id, lhs_r, env, depth + 1)
                {
                    return Some(n);
                }
            }
        }

        // `Math.max(a, b)` / `Math.min(a, b)`
        if r.len() >= 4
            && let IrOp::Bytecode(Instruction::CallMethod(2)) = ops[r.end - 1].op
            && let IrOp::Bytecode(Instruction::GetVar(gv) | Instruction::GetVarUndef(gv)) =
                ops[r.start].op
            && self
                .prog
                .resolve_fn_global_name(mod_id, fn_id, gv)
                .as_deref()
                == Some("Math")
            && let IrOp::Bytecode(Instruction::GetField2(mc)) = ops[r.start + 1].op
            && let Some(mname) = ir_const_string(func, mc)
            && matches!(mname.as_str(), "max" | "min")
            && let Some(args) = split_balanced_arg_slices(ops, (r.start + 2)..(r.end - 1), 2)
        {
            let a =
                self.try_eval_static_number_range(mod_id, fn_id, args[0].clone(), env, depth + 1)?;
            let b =
                self.try_eval_static_number_range(mod_id, fn_id, args[1].clone(), env, depth + 1)?;
            return Some(if mname == "max" { a.max(b) } else { a.min(b) });
        }

        // Binary arithmetic on static numbers
        if r.len() >= 3
            && let IrOp::Bytecode(
                ref
                op @ (Instruction::Add | Instruction::Sub | Instruction::Mul | Instruction::Div),
            ) = ops[r.end - 1].op
            && let Some(pair) = split_balanced_arg_slices(ops, r.start..(r.end - 1), 2)
        {
            let a =
                self.try_eval_static_number_range(mod_id, fn_id, pair[0].clone(), env, depth + 1)?;
            let b =
                self.try_eval_static_number_range(mod_id, fn_id, pair[1].clone(), env, depth + 1)?;
            return Some(match op {
                Instruction::Add => a + b,
                Instruction::Sub => a - b,
                Instruction::Mul => a * b,
                Instruction::Div => a / b,
                _ => return None,
            });
        }

        None
    }

    pub(crate) fn try_eval_static_bool(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
    ) -> Option<bool> {
        let r = self.trim_ir_range(mod_id, fn_id, range);
        match self.resolve_bound_value_of_slice(mod_id, fn_id, r.clone(), env) {
            Some(BoundValue::ConstBool(b)) => return Some(b),
            Some(BoundValue::ConstNum(n)) => return Some(n != 0.0 && !n.is_nan()),
            Some(BoundValue::ConstStr(s)) => return Some(!s.is_empty()),
            Some(BoundValue::ConstUndefined) => return Some(false),
            Some(BoundValue::CallerExpr {
                mod_id: cm,
                fn_id: cf,
                range: cr,
                env: ce,
            }) => return self.try_eval_static_bool(cm, cf, cr, &ce),
            _ => {}
        }
        // Handle `props.x !== undefined` / `props.x === undefined` / `Boolean(props.x)` / `!x`
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        if r.len() >= 2 && matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::Not)) {
            return self
                .try_eval_static_bool(mod_id, fn_id, r.start..(r.end - 1), env)
                .map(|b| !b);
        }
        if r.len() >= 3
            && matches!(ops[r.end - 2].op, IrOp::Bytecode(Instruction::Undefined))
            && matches!(
                ops[r.end - 1].op,
                IrOp::Bytecode(Instruction::StrictNeq | Instruction::StrictEq)
            )
        {
            let is_neq = matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::StrictNeq));
            if let Some(lhs_bv) =
                self.resolve_bound_value_of_slice(mod_id, fn_id, r.start..(r.end - 2), env)
            {
                let is_undef = matches!(lhs_bv, BoundValue::ConstUndefined);
                return Some(if is_neq { !is_undef } else { is_undef });
            }
        }
        // Static numeric comparisons (e.g. `keepCount > 1` inside `perceus-ui/nav` `<Stack>`)
        if r.len() >= 3
            && let IrOp::Bytecode(
                ref op @ (Instruction::Gt
                | Instruction::Gte
                | Instruction::Lt
                | Instruction::Lte
                | Instruction::StrictEq
                | Instruction::StrictNeq),
            ) = ops[r.end - 1].op
            && let Some(pair) = split_balanced_arg_slices(ops, r.start..(r.end - 1), 2)
            && let Some(a) =
                self.try_eval_static_number_range(mod_id, fn_id, pair[0].clone(), env, 0)
            && let Some(b) =
                self.try_eval_static_number_range(mod_id, fn_id, pair[1].clone(), env, 0)
        {
            return Some(match op {
                Instruction::Gt => a > b,
                Instruction::Gte => a >= b,
                Instruction::Lt => a < b,
                Instruction::Lte => a <= b,
                Instruction::StrictEq => a == b,
                Instruction::StrictNeq => a != b,
                _ => return None,
            });
        }
        None
    }

    pub(crate) fn try_eval_static_num(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        val: &FrontEndJsxAttrValue,
        env: &ViewEnv,
    ) -> Option<f64> {
        if let FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(eid),
            ..
        } = val
            && let Some(raw) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                *eid,
            )
        {
            let r = self.trim_ir_range(mod_id, owner_fn, raw);
            if let Some(BoundValue::ConstNum(n)) =
                self.resolve_bound_value_of_slice(mod_id, owner_fn, r, env)
            {
                return Some(n);
            }
        }
        None
    }

    pub(crate) fn flatten_text_children(
        &self,
        mod_id: ModuleId,
        children: &[FrontEndJsxChild],
        out: &mut Vec<FrontEndJsxChild>,
    ) {
        for ch in children {
            match ch {
                FrontEndJsxChild::Element(cid) => {
                    let nested = self.prog.modules[mod_id].tree.jsx_views[*cid].clone();
                    self.flatten_text_children(mod_id, &nested.children, out);
                }
                other => out.push(other.clone()),
            }
        }
    }

    pub(crate) fn try_decompose_direct_text_chunks(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        children: &[FrontEndJsxChild],
    ) -> Option<Vec<DirectTextChunk>> {
        let mut raw_chunks = Vec::new();
        for ch in children {
            match ch {
                FrontEndJsxChild::Text { value, .. } => {
                    if !value.is_empty() {
                        raw_chunks.push(DirectTextChunk::Static(value.clone()));
                    }
                }
                FrontEndJsxChild::Expr {
                    mark_expr_id: Some(eid),
                    ..
                } => {
                    let raw = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                        &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                        *eid,
                    )?;
                    let r = self.trim_ir_range(mod_id, owner_fn, raw);
                    self.decompose_text_expr_range(mod_id, owner_fn, r, 0, false, &mut raw_chunks);
                }
                _ => return None,
            }
        }

        // Merge adjacent `Static` chunks and drop empty `Static("")`
        let mut merged: Vec<DirectTextChunk> = Vec::with_capacity(raw_chunks.len());
        for ch in raw_chunks {
            match ch {
                DirectTextChunk::Static(s) => {
                    if s.is_empty() {
                        continue;
                    }
                    if let Some(DirectTextChunk::Static(prev)) = merged.last_mut() {
                        prev.push_str(&s);
                    } else {
                        merged.push(DirectTextChunk::Static(s));
                    }
                }
                other => merged.push(other),
            }
        }

        // Count dynamic operand slots and total `ConcatN` operands (`MAX_CONCAT_OPERANDS = 8`)
        let mut dyn_slots = 0usize;
        let mut concat_ops = 0usize;
        for ch in &merged {
            match ch {
                DirectTextChunk::Static(_) => concat_ops += 1,
                DirectTextChunk::Expr(_) | DirectTextChunk::StrExpr(_) => {
                    dyn_slots += 1;
                    concat_ops += 1;
                }
                DirectTextChunk::Cond {
                    then_parts,
                    else_parts,
                    ..
                } => {
                    let k = then_parts.len().max(else_parts.len()).max(1);
                    dyn_slots += k;
                    concat_ops += k;
                }
            }
        }
        if dyn_slots == 0 || dyn_slots > 6 {
            return None;
        }
        // If `concat_ops >= 2` and item 0 is not `Static`, we prepend `Static("")` so `left_is_str == true` in `perceus.rs`!
        let needs_leading_empty =
            concat_ops >= 2 && !matches!(merged.first(), Some(DirectTextChunk::Static(_)));
        let total_ops = concat_ops + usize::from(needs_leading_empty);
        if total_ops > 8 {
            return None;
        }
        Some(merged)
    }

    pub(crate) fn decompose_text_expr_range(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        raw_range: Range<usize>,
        depth: usize,
        in_string_expr: bool,
        out: &mut Vec<DirectTextChunk>,
    ) {
        let r = self.trim_ir_range(mod_id, owner_fn, raw_range);
        if r.is_empty() {
            return;
        }
        let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
        let ops = &func.ops;

        // 1. Single string/null/undefined/bool constant
        if r.len() == 1 {
            match ops[r.start].op {
                IrOp::PushConstant(c) | IrOp::Bytecode(Instruction::PushConst(c)) => {
                    if let Some(s) = ir_const_string(func, c) {
                        out.push(DirectTextChunk::Static(s));
                        return;
                    }
                }
                IrOp::Bytecode(Instruction::Undefined) => {
                    if in_string_expr {
                        out.push(DirectTextChunk::Static("undefined".to_owned()));
                    }
                    return;
                }
                IrOp::Bytecode(Instruction::Null) => {
                    if in_string_expr {
                        out.push(DirectTextChunk::Static("null".to_owned()));
                    }
                    return;
                }
                IrOp::Bytecode(Instruction::PushTrue) => {
                    if in_string_expr {
                        out.push(DirectTextChunk::Static("true".to_owned()));
                    }
                    return;
                }
                IrOp::Bytecode(Instruction::PushFalse) => {
                    if in_string_expr {
                        out.push(DirectTextChunk::Static("false".to_owned()));
                    }
                    return;
                }
                _ => {}
            }
        }

        if depth >= 4 {
            out.push(if in_string_expr {
                DirectTextChunk::StrExpr(r)
            } else {
                DirectTextChunk::Expr(r)
            });
            return;
        }

        // 2. Untagged template literal: `PushConstant(prefix); GetField2("concat"); <args...>; TemplateCall { argument_count, method: true }`
        if r.len() >= 3
            && let IrOp::TemplateCall {
                argument_count,
                method: true,
            } = ops[r.end - 1].op
            && let IrOp::PushConstant(pc) | IrOp::Bytecode(Instruction::PushConst(pc)) =
                ops[r.start].op
            && let Some(prefix_s) = ir_const_string(func, pc)
            && let IrOp::Bytecode(Instruction::GetField2(mc)) = ops[r.start + 1].op
            && ir_const_string(func, mc).as_deref() == Some("concat")
            && let Some(arg_slices) =
                split_balanced_arg_slices(ops, (r.start + 2)..(r.end - 1), argument_count as usize)
        {
            if !prefix_s.is_empty() {
                out.push(DirectTextChunk::Static(prefix_s));
            }
            for ar in arg_slices {
                self.decompose_text_expr_range(mod_id, owner_fn, ar, depth + 1, true, out);
            }
            return;
        }

        // 3. String `+` concatenation where at least one side is a static string literal or template literal
        if r.len() >= 3
            && matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::Add))
            && let Some(pair) = split_balanced_arg_slices(ops, r.start..(r.end - 1), 2)
        {
            let l_r = self.trim_ir_range(mod_id, owner_fn, pair[0].clone());
            let r_r = self.trim_ir_range(mod_id, owner_fn, pair[1].clone());
            let side_is_str = |sr: &Range<usize>| -> bool {
                !sr.is_empty()
                    && ((sr.len() == 1
                        && matches!(
                            ops[sr.start].op,
                            IrOp::PushConstant(c) | IrOp::Bytecode(Instruction::PushConst(c))
                            if ir_const_string(func, c).is_some()
                        ))
                        || matches!(ops[sr.end - 1].op, IrOp::TemplateCall { method: true, .. }))
            };
            if side_is_str(&l_r) || side_is_str(&r_r) {
                self.decompose_text_expr_range(mod_id, owner_fn, l_r, depth + 1, true, out);
                self.decompose_text_expr_range(mod_id, owner_fn, r_r, depth + 1, true, out);
                return;
            }
        }

        // 4. Ternary `cond ? then_expr : else_expr` (only at top level `depth == 0` so no nested `Cond`)
        if depth == 0 {
            let mut furthest_jump = r.start;
            for idx in r.start..r.end {
                if let IrOp::Bytecode(Instruction::IfFalse(else_t)) = ops[idx].op {
                    let else_pc = else_t as usize;
                    if furthest_jump <= idx
                        && else_pc > idx + 1
                        && else_pc < r.end
                        && let IrOp::Bytecode(Instruction::Goto(end_t)) = ops[else_pc - 1].op
                        && (end_t as usize) == r.end
                    {
                        let cond_r = self.trim_ir_range(mod_id, owner_fn, r.start..idx);
                        if !cond_r.is_empty() {
                            let mut t_parts = Vec::new();
                            let mut e_parts = Vec::new();
                            self.decompose_text_expr_range(
                                mod_id,
                                owner_fn,
                                (idx + 1)..(else_pc - 1),
                                depth + 1,
                                in_string_expr,
                                &mut t_parts,
                            );
                            self.decompose_text_expr_range(
                                mod_id,
                                owner_fn,
                                else_pc..r.end,
                                depth + 1,
                                in_string_expr,
                                &mut e_parts,
                            );
                            let flat_only = |ps: &[DirectTextChunk]| {
                                ps.len() <= 5
                                    && ps
                                        .iter()
                                        .all(|p| !matches!(p, DirectTextChunk::Cond { .. }))
                            };
                            if flat_only(&t_parts) && flat_only(&e_parts) {
                                out.push(DirectTextChunk::Cond {
                                    cond: cond_r,
                                    then_parts: t_parts,
                                    else_parts: e_parts,
                                });
                                return;
                            }
                        }
                    }
                }
                if let IrOp::Bytecode(
                    Instruction::Goto(t)
                    | Instruction::IfFalse(t)
                    | Instruction::IfTrue(t)
                    | Instruction::Catch(t),
                ) = ops[idx].op
                {
                    furthest_jump = furthest_jump.max(t as usize);
                }
            }
        }

        out.push(if in_string_expr {
            DirectTextChunk::StrExpr(r)
        } else {
            DirectTextChunk::Expr(r)
        });
    }

    pub(crate) fn try_peek_preamble_linear_find(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start: usize,
        limit: usize,
        env: &ViewEnv,
    ) -> Option<(usize, u16, Range<usize>, Range<usize>)> {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        let ve = find_n_values_end_until(ops, start, limit, 1, |ve| {
            ve < limit
                && matches!(
                    ops[ve].op,
                    IrOp::Bytecode(Instruction::InitializeLocal(_) | Instruction::PutLocal(_))
                )
        })?;
        let IrOp::Bytecode(Instruction::InitializeLocal(dst) | Instruction::PutLocal(dst)) =
            ops[ve].op
        else {
            return None;
        };
        let is_const = func.bindings.iter().any(|b| {
            b.storage == BindingStorage::Local(dst)
                && matches!(
                    b.kind,
                    crate::engine::compiler::model::bindings::BindingKind::Lexical {
                        is_const: true
                    }
                )
        });
        if !is_const {
            return None;
        }
        let r = self.trim_ir_range(mod_id, fn_id, start..ve);
        if r.len() < 3 {
            return None;
        }
        let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[r.start].op
        else {
            return None;
        };
        if self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
            != Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Find))
        {
            return None;
        }
        let IrOp::Bytecode(Instruction::Call(2)) = ops[r.end - 1].op else {
            return None;
        };
        let arg_slices = split_balanced_arg_slices(ops, (r.start + 1)..(r.end - 1), 2)?;
        let r1 = self.trim_ir_range(mod_id, fn_id, arg_slices[1].clone());
        if r1.len() != 1 || !matches!(ops[r1.start].op, IrOp::MakeClosure(_)) {
            return None;
        }
        let Some(BoundValue::ModelPath {
            ty: Some(ModelType::Array(elem_ty)),
            ..
        }) = self.resolve_bound_value_of_slice(mod_id, fn_id, arg_slices[0].clone(), env)
        else {
            return None;
        };
        if !elem_ty.is_linear_heap() {
            return None;
        }
        Some((ve + 1, dst, r, arg_slices[0].clone()))
    }

    pub(crate) fn try_peek_preamble_props_destructuring_end(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start: usize,
        limit: usize,
        env: &ViewEnv,
    ) -> Option<(usize, Range<usize>, BTreeMap<String, BoundValue>)> {
        if start + 2 >= limit {
            return None;
        }
        let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;

        // Form A: QuickJS control-inverted lexical destructuring (`destructuring.rs:parse_binding_declaration`):
        // `start: Goto(init_t); (start+1): <object_binding_pattern>; (init_t-1): Goto(done_t); init_t: <props_expr>; (done_t-1): Goto(start+1); done_t:`
        if let IrOp::Bytecode(Instruction::Goto(init_t_u32)) = ops[start].op {
            let init_t = init_t_u32 as usize;
            if init_t > start + 2
                && init_t < limit
                && let IrOp::Bytecode(Instruction::Goto(done_t_u32)) = ops[init_t - 1].op
            {
                let done_t = done_t_u32 as usize;
                if done_t > init_t + 1
                    && done_t <= limit
                    && matches!(
                        ops[done_t - 1].op,
                        IrOp::Bytecode(Instruction::Goto(back_u32)) if back_u32 as usize == start + 1
                    )
                    && let Some(BoundValue::PropsObject(pmap)) =
                        self.resolve_bound_value_of_slice(mod_id, fn_id, init_t..(done_t - 1), env)
                {
                    return Some((done_t, (start + 1)..(init_t - 1), pmap));
                }
            }
        }

        // Form B: Direct `<props>; ToObject; ...; Drop`
        let Some(BoundValue::PropsObject(pmap)) =
            self.resolve_bound_value_of_slice(mod_id, fn_id, start..(start + 1), env)
        else {
            return None;
        };
        if !matches!(ops[start + 1].op, IrOp::Bytecode(Instruction::ToObject)) {
            return None;
        }
        let mut h = 1i32;
        let mut furthest_jump = start + 2;
        for (idx, sop) in ops.iter().enumerate().take(limit).skip(start + 2) {
            match &sop.op {
                IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_) => {}
                IrOp::PushConstant(_) | IrOp::MakeClosure(_) => h += 1,
                IrOp::Bytecode(insn) => {
                    let (pops, pushes, jt) = insn_stack_effect(insn)?;
                    if h - pops < 0 {
                        return None;
                    }
                    h = h - pops + pushes;
                    if let Some(t) = jt {
                        furthest_jump = furthest_jump.max(t as usize);
                    }
                    if h == 0 && furthest_jump <= idx + 1 && matches!(insn, Instruction::Drop) {
                        return Some((idx + 1, (start + 2)..(idx + 1), pmap));
                    }
                }
                _ => return None,
            }
        }
        None
    }

    pub(crate) fn try_apply_preamble_props_destructuring(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start: usize,
        limit: usize,
        env: &mut ViewEnv,
    ) -> Option<usize> {
        let (end_idx, pat_range, pmap) =
            self.try_peek_preamble_props_destructuring_end(mod_id, fn_id, start, limit, env)?;
        self.extract_props_destructuring_bindings(mod_id, fn_id, pat_range, &pmap, env);
        Some(end_idx)
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn try_match_local_hook_decl(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start: usize,
        limit: usize,
    ) -> Option<(usize, u16, Vec<(String, Range<usize>)>)> {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[start].op
        else {
            return None;
        };
        if self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
            != Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Local))
        {
            return None;
        }
        if start + 3 >= limit || !matches!(ops[start + 1].op, IrOp::Bytecode(Instruction::Object)) {
            return None;
        }
        let mut p = start + 2;
        let mut fields = Vec::new();
        while p < limit {
            if matches!(ops[p].op, IrOp::Bytecode(Instruction::Call(1)))
                && p + 1 < limit
                && let IrOp::Bytecode(
                    Instruction::InitializeLocal(dst) | Instruction::PutLocal(dst),
                ) = ops[p + 1].op
            {
                return Some((p + 2, dst, fields));
            }
            let ve = find_n_values_end_until(ops, p, limit, 1, |ve| {
                ve < limit && matches!(ops[ve].op, IrOp::Bytecode(Instruction::DefineField(_)))
            })?;
            if let IrOp::Bytecode(Instruction::DefineField(kc)) = ops[ve].op
                && let Some(kname) = ir_const_string(func, kc)
            {
                fields.push((kname, p..ve));
                p = ve + 1;
            } else {
                return None;
            }
        }
        None
    }

    pub(crate) fn infer_local_init_kind(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &ViewEnv,
    ) -> u8 {
        let r = self.trim_ir_range(mod_id, fn_id, range);
        match self.resolve_bound_value_of_slice(mod_id, fn_id, r.clone(), env) {
            Some(BoundValue::ConstNum(_)) => return 0,
            Some(BoundValue::ConstBool(_)) => return 1,
            Some(BoundValue::ConstStr(_)) => return 2,
            _ => {}
        }
        let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
        if r.len() == 1 {
            match ops[r.start].op {
                IrOp::Bytecode(Instruction::PushTrue | Instruction::PushFalse) => return 1,
                IrOp::Bytecode(Instruction::PushI32(_)) => return 0,
                IrOp::Bytecode(Instruction::Object | Instruction::ArrayFrom(_)) => return 3,
                _ => {}
            }
        }
        if r.start < r.end
            && matches!(
                ops[r.end - 1].op,
                IrOp::Bytecode(
                    Instruction::Object | Instruction::ArrayFrom(_) | Instruction::DefineField(_),
                )
            )
        {
            return 3;
        }
        0
    }

    pub(crate) fn try_match_symbolic_preamble_alias(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start: usize,
        limit: usize,
        env: &ViewEnv,
    ) -> Option<(usize, u16, BoundValue)> {
        let func = &self.prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        let ve = find_n_values_end_until(ops, start, limit, 1, |ve| {
            ve < limit
                && matches!(
                    ops[ve].op,
                    IrOp::Bytecode(Instruction::InitializeLocal(_) | Instruction::PutLocal(_))
                )
        })?;
        let IrOp::Bytecode(Instruction::InitializeLocal(dst) | Instruction::PutLocal(dst)) =
            ops[ve].op
        else {
            return None;
        };
        // Only symbolically bind `const` locals!
        let is_const = func.bindings.iter().any(|b| {
            b.storage == BindingStorage::Local(dst)
                && matches!(
                    b.kind,
                    crate::engine::compiler::model::bindings::BindingKind::Lexical {
                        is_const: true
                    }
                )
        });
        if !is_const {
            return None;
        }
        // Check if `start..ve` is a `ModelPath`, linear array element `arr[idxExpr]`, `CallbackArrow`, or `select(...)`!
        if let Some(bv) = self.resolve_bound_value_of_slice(mod_id, fn_id, start..ve, env)
            && matches!(&bv, BoundValue::ModelPath { ty, .. } if ty.as_ref().is_some_and(ModelType::is_linear_heap))
        {
            return Some((ve + 1, dst, bv));
        }
        let r = self.trim_ir_range(mod_id, fn_id, start..ve);
        if r.len() >= 3
            && matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::GetArrayEl))
            && let Some(parts) = split_balanced_arg_slices(ops, r.start..(r.end - 1), 2)
            && let Some(BoundValue::ModelPath {
                ty: Some(ModelType::Array(elem_ty)),
                ..
            }) = self.resolve_bound_value_of_slice(mod_id, fn_id, parts[0].clone(), env)
            && elem_ty.is_linear_heap()
        {
            return Some((
                ve + 1,
                dst,
                BoundValue::CallerExpr {
                    mod_id,
                    fn_id,
                    range: r,
                    env: Rc::new(env.clone()),
                },
            ));
        }
        if r.len() == 1
            && let IrOp::MakeClosure(mc) = ops[r.start].op
            && let Some(IrConstant::Child(cfid)) = func.constants.get(mc as usize)
        {
            return Some((
                ve + 1,
                dst,
                BoundValue::CallbackArrow {
                    mod_id,
                    arrow_fn_id: *cfid,
                    env: Rc::new(env.clone()),
                },
            ));
        }
        if let Some(n) = self.try_eval_static_number_range(mod_id, fn_id, r.clone(), env, 0) {
            return Some((ve + 1, dst, BoundValue::ConstNum(n)));
        }
        if self
            .try_unwrap_simple_select(mod_id, fn_id, r.clone(), env)
            .is_some()
        {
            return Some((
                ve + 1,
                dst,
                BoundValue::CallerExpr {
                    mod_id,
                    fn_id,
                    range: r,
                    env: Rc::new(env.clone()),
                },
            ));
        }
        None
    }

    pub(crate) fn resolve_event_handler_arrow(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        val: &FrontEndJsxAttrValue,
        env: &ViewEnv,
    ) -> Option<(ModuleId, FunctionId, ViewEnv)> {
        let FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(eid),
            ..
        } = val
        else {
            return None;
        };
        let raw = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
            &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
            *eid,
        )?;
        let r = self.trim_ir_range(mod_id, owner_fn, raw);
        if let Some(BoundValue::CallbackArrow {
            mod_id: cm,
            arrow_fn_id: cf,
            env: cenv,
        }) = self.resolve_bound_value_of_slice(mod_id, owner_fn, r.clone(), env)
        {
            return Some((cm, cf, (*cenv).clone()));
        }
        // Check ternary `props.disabled ? undefined : props.onPress` / `props.disabled ? undefined : () => ...`!
        let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
        for idx in r.start..r.end {
            if let IrOp::Bytecode(Instruction::IfFalse(else_t)) = func.ops[idx].op {
                let else_pc = else_t as usize;
                if else_pc > idx + 1
                    && else_pc < r.end
                    && let Some(const_b) =
                        self.try_eval_static_bool(mod_id, owner_fn, r.start..idx, env)
                {
                    let sub_r = if const_b {
                        self.trim_ir_range(mod_id, owner_fn, (idx + 1)..(else_pc - 1))
                    } else {
                        self.trim_ir_range(mod_id, owner_fn, else_pc..r.end)
                    };
                    if let Some(BoundValue::CallbackArrow {
                        mod_id: cm,
                        arrow_fn_id: cf,
                        env: cenv,
                    }) = self.resolve_bound_value_of_slice(mod_id, owner_fn, sub_r.clone(), env)
                    {
                        return Some((cm, cf, (*cenv).clone()));
                    }
                    if sub_r.len() == 1
                        && let IrOp::MakeClosure(mc) = func.ops[sub_r.start].op
                        && let Some(IrConstant::Child(cfid)) = func.constants.get(mc as usize)
                    {
                        return Some((mod_id, *cfid, env.clone()));
                    }
                }
            }
        }
        if r.len() == 1
            && let IrOp::MakeClosure(mc) = func.ops[r.start].op
            && let Some(IrConstant::Child(cfid)) = func.constants.get(mc as usize)
        {
            return Some((mod_id, *cfid, env.clone()));
        }
        None
    }

    pub(crate) fn infer_handler_bound_scalar_kind(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        h_env: &ViewEnv,
        expected_kind: Option<FlatScalarKind>,
    ) -> FlatScalarKind {
        let r = self.trim_ir_range(mod_id, fn_id, range);
        match self.resolve_bound_value_of_slice(mod_id, fn_id, r.clone(), h_env) {
            Some(BoundValue::ConstBool(_)) => return FlatScalarKind::Boolean,
            Some(BoundValue::ConstStr(_)) => return FlatScalarKind::String,
            Some(BoundValue::ConstNum(_)) => return FlatScalarKind::Number,
            Some(BoundValue::UnitArg { is_string, .. })
            | Some(BoundValue::BuilderLocal { is_string, .. }) => {
                return if is_string {
                    FlatScalarKind::String
                } else {
                    FlatScalarKind::Number
                };
            }
            Some(BoundValue::ModelPath {
                ty: Some(ref t), ..
            }) => match t {
                ModelType::Boolean => return FlatScalarKind::Boolean,
                ModelType::String | ModelType::StringEnum(_) => return FlatScalarKind::String,
                ModelType::Number => return FlatScalarKind::Number,
                _ => {}
            },
            Some(BoundValue::PreambleLocal {
                scalar_kind: Some(sk),
                ..
            }) => return sk,
            Some(BoundValue::CallerExpr {
                mod_id: cm,
                fn_id: cf,
                range: cr,
                env: cenv,
            }) => {
                return self.infer_handler_bound_scalar_kind(cm, cf, cr, &cenv, expected_kind);
            }
            _ => {}
        }
        if let Some(ek) = expected_kind {
            return ek;
        }
        self.infer_handler_arg_scalar_kind(mod_id, fn_id, r, h_env)
    }

    pub(crate) fn infer_handler_arg_scalar_kind(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        h_env: &ViewEnv,
    ) -> FlatScalarKind {
        let r = self.trim_ir_range(mod_id, fn_id, range);
        match self.resolve_bound_value_of_slice(mod_id, fn_id, r.clone(), h_env) {
            Some(BoundValue::ConstBool(_)) => return FlatScalarKind::Boolean,
            Some(BoundValue::ConstStr(_)) => return FlatScalarKind::String,
            Some(BoundValue::ConstNum(_)) => return FlatScalarKind::Number,
            Some(BoundValue::UnitArg { is_string, .. }) => {
                return if is_string {
                    FlatScalarKind::String
                } else {
                    FlatScalarKind::Number
                };
            }
            Some(BoundValue::PreambleLocal {
                scalar_kind: Some(sk),
                ..
            }) => return sk,
            Some(BoundValue::ModelPath {
                ty: Some(ref t), ..
            }) => match t {
                ModelType::Boolean => return FlatScalarKind::Boolean,
                ModelType::String | ModelType::StringEnum(_) => return FlatScalarKind::String,
                _ => return FlatScalarKind::Number,
            },
            _ => {}
        }
        let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
        if !r.is_empty()
            && matches!(
                ops[r.end - 1].op,
                IrOp::Bytecode(
                    Instruction::Not
                        | Instruction::StrictEq
                        | Instruction::StrictNeq
                        | Instruction::Lt
                        | Instruction::Gt
                        | Instruction::Lte
                        | Instruction::Gte
                )
            )
        {
            return FlatScalarKind::Boolean;
        }
        FlatScalarKind::Number
    }

    pub(crate) fn slice_uses_handler_event_arg(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        h_env: &ViewEnv,
    ) -> bool {
        let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
        for idx in range {
            match ops[idx].op {
                IrOp::Bytecode(Instruction::GetArg(a)) => {
                    if matches!(h_env.args.get(&a), Some(BoundValue::UnitArg { arg_idx, .. }) if *arg_idx >= 1000)
                    {
                        return true;
                    }
                }
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    if matches!(
                        h_env.locals.get(&l),
                        Some(BoundValue::UnitArg { arg_idx, .. }) if *arg_idx >= 1000
                    ) || matches!(h_env.locals.get(&l), Some(BoundValue::LocalRecord { .. }))
                    {
                        return true;
                    }
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    if matches!(
                        h_env.closures.get(&cv),
                        Some(BoundValue::LocalRecord { .. })
                    ) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    pub(crate) fn slice_uses_handler_local(
        &self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        h_env: &ViewEnv,
    ) -> bool {
        let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
        for idx in range {
            match ops[idx].op {
                IrOp::Bytecode(Instruction::GetArg(a)) => {
                    if matches!(h_env.args.get(&a), Some(BoundValue::HandlerLocal { .. })) {
                        return true;
                    }
                }
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    if matches!(h_env.locals.get(&l), Some(BoundValue::HandlerLocal { .. })) {
                        return true;
                    }
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    if matches!(
                        h_env.closures.get(&cv),
                        Some(BoundValue::HandlerLocal { .. })
                    ) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
}

pub(crate) fn comp_takes_direct_focus_param(
    prog: &LinkedProgram,
    comp: &crate::engine::compiler::ui::module_graph::LinkedComponent,
) -> bool {
    let tree = &prog.modules[comp.module_id].tree;
    tree.ui_meta.param_types.iter().any(|(fid, pidx, ty)| {
        *fid == comp.fn_id
            && *pidx == 0
            && matches!(ty, crate::engine::compiler::ui::front_end::UiTypeExpr::Ref { name, .. } if name == "Focus")
    })
}

pub(in crate::engine::compiler) fn find_jsx_subtree_start_op(
    tree: &crate::engine::compiler::model::ir::function::FunctionTree<'_>,
    owner_fn: FunctionId,
    node_id: usize,
) -> Option<usize> {
    let mut expr_ids = Vec::new();
    collect_jsx_subtree_expr_ids(node_id, &tree.jsx_views, &mut expr_ids);
    let ops = &tree.functions[owner_fn].ops;
    let ui_jsx_pos = ops
        .iter()
        .position(|s| matches!(s.op, IrOp::UiJsx(id) if id as usize == node_id))?;
    let mut min_pos = ui_jsx_pos;
    if !expr_ids.is_empty() {
        for (idx, sop) in ops.iter().enumerate().take(ui_jsx_pos) {
            if let IrOp::UiMark(mid) = sop.op
                && let Some(UiMarkKind::JsxExprStart(eid)) = tree.ui_meta.marks.get(mid as usize)
                && expr_ids.contains(eid)
            {
                min_pos = min_pos.min(idx);
            }
        }
    }
    Some(min_pos)
}

pub(crate) fn collect_jsx_subtree_expr_ids(
    node_id: usize,
    all_nodes: &[FrontEndJsxNode],
    out: &mut Vec<u32>,
) {
    let node = &all_nodes[node_id];
    if let Some(eid) = node.tag_mark_expr_id {
        out.push(eid);
    }
    for attr in &node.attributes {
        match attr {
            FrontEndJsxAttr::Named { value, .. } => match value {
                FrontEndJsxAttrValue::Expr {
                    mark_expr_id: Some(eid),
                    ..
                } => out.push(*eid),
                FrontEndJsxAttrValue::Jsx(cid) => {
                    collect_jsx_subtree_expr_ids(*cid, all_nodes, out);
                }
                _ => {}
            },
            FrontEndJsxAttr::Spread {
                mark_expr_id: Some(eid),
                ..
            } => out.push(*eid),
            _ => {}
        }
    }
    for ch in &node.children {
        match ch {
            FrontEndJsxChild::Element(cid) => collect_jsx_subtree_expr_ids(*cid, all_nodes, out),
            FrontEndJsxChild::Expr {
                mark_expr_id: Some(eid),
                ..
            } => out.push(*eid),
            _ => {}
        }
    }
}
