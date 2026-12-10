//! Single-frontend Incremental View, Hoisted Event Handler, Control-Flow Region, Component
//! Specialization (`nav.tsx` / `kit.tsx`), and Subscription Bytecode Lowering
//! (`docs/perceus-ui/implementation.md#26-views-and-regions`, `#27-handlers-and-lenses`, `#3-dirty-paths`).
//!
//! Lowers `FrontEndJsxNode`s and `FunctionIr::ops` directly into `TreeBorrow`-verified
//! `StackFnBuilder` `UnlinkedFunction`s with **zero** TypeScript source-text generation (`D9`)
//! and **zero** duplicate runtime kernel strings (`D15`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::rc::Rc;

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::{ClosureSource, TsStructSchema, TsTypeHint};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::bindings::BindingStorage;
use crate::engine::compiler::model::ir::{FunctionId, IrConstant, IrOp};
use crate::engine::compiler::ui::dirty::{DirtyAllocation, DirtyMask};
use crate::engine::compiler::ui::emitter::{
    ForwardIrBuilder, JumpOp, LabelId, ModuleClosureTarget, ModuleIrLinker, StackFnBuilder,
    ensure_ir_string_const, instruction_jump_target_mut,
};
use crate::engine::compiler::ui::front_end::UiMarkKind;
use crate::engine::compiler::ui::jsx::{
    FrontEndJsxAttr, FrontEndJsxAttrValue, FrontEndJsxChild, FrontEndJsxNode,
};
use crate::engine::compiler::ui::model::{FlatArgShape, FlatScalarKind, ModelLayout, ModelType};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ResolvedSymbol, closure_name_string, ir_const_string,
};
use crate::engine::compiler::ui::plan::{
    PlannedAnchor, PlannedBinding, PlannedBindingKind, PlannedChildUnit, PlannedCleanup,
    PlannedHandler, PlannedNode, PlannedParent, PlannedRegion, PlannedRegionKind,
    PlannedRegistration, PlannedRoot, UnitSlotCounts, ViewPlan, ViewUnitPlan, verify_view_plan,
};
use crate::engine::compiler::ui::reference::{
    BundleModuleLinks, CompiledClassAttr, CondClassInput, ProgramStyles, find_n_values_end_until,
    insn_stack_effect, split_balanced_arg_slices,
};
use crate::engine::compiler::ui::style::STYLE_ID_NONE;
use crate::engine::compiler::ui::summary::{ModelPath, ProgramSummaries};
use crate::engine::compiler::ui::tx::{
    CompiledTransactions, DirtyRuntimeSlots, LensKind, LensRegistry, OwnershipObligation,
    bind_bundle_local_in_module_fn, decouple_tx_fx_callbacks_from_param0,
    inline_nav_read_helpers_in_fn, lower_for_of_model_arrays_in_fn,
};
use crate::engine::value::{JsString, PrimitiveValue};

/// Host UI operation encoding mode (`Implementation §7.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HostEncoding {
    #[default]
    Direct,
    CommandBuffer,
}

// Event mask constants (must match `packages/perceus-ui/src/kernel/constants.ts` 1:1)
pub const EVT_PRESS: i32 = 1 << 0;
pub const EVT_LONG_PRESS: i32 = 1 << 1;
pub const EVT_PAN_START: i32 = 1 << 2;
pub const EVT_PAN_MOVE: i32 = 1 << 3;
pub const EVT_PAN_END: i32 = 1 << 4;
pub const EVT_SWIPE: i32 = 1 << 5;
pub const EVT_FOCUS: i32 = 1 << 6;
pub const EVT_BLUR: i32 = 1 << 7;
pub const EVT_INPUT: i32 = 1 << 8;
pub const EVT_SUBMIT: i32 = 1 << 9;
pub const EVT_SCROLL: i32 = 1 << 10;
pub const EVT_END_REACHED: i32 = 1 << 11;

#[must_use]
pub fn event_attr_mask(name: &str) -> Option<i32> {
    Some(match name {
        "onPress" => EVT_PRESS,
        "onLongPress" => EVT_LONG_PRESS,
        "onPanStart" => EVT_PAN_START,
        "onPanMove" => EVT_PAN_MOVE,
        "onPanEnd" => EVT_PAN_END,
        "onSwipe" => EVT_SWIPE,
        "onFocus" => EVT_FOCUS,
        "onBlur" => EVT_BLUR,
        "onInput" => EVT_INPUT,
        "onSubmit" => EVT_SUBMIT,
        "onScroll" => EVT_SCROLL,
        "onEndReached" => EVT_END_REACHED,
        _ => return None,
    })
}

/// Exact PocketJS `PROP_ID` table (delegated to `oxide_core::ui_host::HOST_STYLE_PROPS`, single source of truth).
#[must_use]
pub fn host_style_prop_id(name: &str) -> Option<i32> {
    oxide_core::ui_host::host_style_prop_id(name)
}

/// Complete compiled view, hoisted handler, and subscription artifacts ready for `codegen.rs`.
pub struct CompiledViews {
    pub root_mount_local: Option<u16>,
    pub root_direct_patch: Option<(String, u16)>,
    pub root_unmount_local: Option<u16>,
    pub subs_fn_local: Option<u16>,
    pub event_dispatcher_local: u16,
    pub has_events: bool,
    pub last_mounted_inst_local: u16,
    pub root_inst_local: u16,
    pub fn_inits: Vec<(u16, u32)>,
    pub extra_module_closures: BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    pub ownership_obligations: Vec<OwnershipObligation>,
    pub view_plan: ViewPlan,
}

/// Cached framework kernel `bundle_fn` locals looked up once from `/__perceus_ui__/index.ts`.
#[derive(Clone, Copy, Debug)]
struct KernelLocals {
    nodes: u16,
    nums: u16,
    vals: u16,
    cap_nums: u16,
    cap_strs: u16,
    loc_nums: u16,
    loc_strs: u16,
    alloc_inst: u16,
    free_inst: u16,
    node_base: u16,
    num_base: u16,
    val_base: u16,
    cap_num_base: u16,
    cap_str_base: u16,
    loc_num_base: u16,
    loc_str_base: u16,
    consume_inst_local_dirty: u16,
    has_frame_local_dirty: u16,
    defer_init: u16,
    mark_local_dirty: u16,
    bind_event: u16,
    set_debug_name: u16,
    set_focusable: u16,
    set_hit_rect: u16,
    create: u16,
    destroy: u16,
    insert: u16,
    remove: u16,
    style: u16,
    style_id: u16,
    prop: u16,
    text: u16,
    image: u16,
    record_binding_eval: u16,
    get_overlay_root: u16,
    resolve_texture: u16,
    reg_text_input: u16,
    unreg_text_input: u16,
    reg_scroll: u16,
    unreg_scroll: u16,
    push_focus_scope: u16,
    pop_focus_scope: u16,
    alloc_region: u16,
    free_region: u16,
    region_parent: u16,
    region_anchor: u16,
    set_region_anchor: u16,
    region_set_fallback_node: u16,
    region_count: u16,
    region_inst: u16,
    region_node: u16,
    region_set_count: u16,
    region_set_slot: u16,
    branch_begin: u16,
    branch_record_mount: u16,
    branch_inst: u16,
    branch_node: u16,
    branch_max_count: u16,
    branch_pend_branch: u16,
    branch_pend_inst: u16,
    branch_pend_node: u16,
    for_stage_begin: u16,
    for_stage_end: u16,
    for_stage_reset: u16,
    for_stage_num: u16,
    for_stage_str: u16,
    for_build_plan_num: u16,
    for_build_plan_str: u16,
    for_build_dirty_plan: u16,
    for_plan_op: u16,
    for_plan_a: u16,
    for_plan_b: u16,
    for_plan_c: u16,
    for_cursor_anchor: u16,
    for_record_mount: u16,
    for_record_mount_cursor: u16,
    for_apply_move_cursor: u16,
    for_apply_keep_cursor: u16,
    stg_num: u16,
    stg_str: u16,
    stg_orig: u16,
    plan_words: u16,
    reg_insts: u16,
    reg_nodes: u16,
    reg_parent: u16,
    begin_aot_msg: u16,
    push_arg_num: u16,
    push_arg_bool: u16,
    push_arg_str: u16,
    commit_aot_msg: u16,
    enqueue0: u16,
    enqueue_aot_lens: u16,
    dispatch_generic: u16,
    sub_every: u16,
    sub_after: u16,
    sub_frame: u16,
    sub_button: u16,
    sub_listen: u16,
    sub_task: u16,
    cost: u16,
    inst_nb: u16,
    inst_qb: u16,
    inst_vb: u16,
    inst_cnb: u16,
    inst_csb: u16,
    inst_lnb: u16,
    inst_lsb: u16,
    frame_local_dirty: u16,
}

#[derive(Clone, Copy, Debug)]
struct DirectHostLocals {
    style: u16,
    prop: u16,
    text: u16,
}

impl KernelLocals {
    fn resolve(links: &BundleModuleLinks, prog: &LinkedProgram) -> Result<Self, String> {
        let g = |n: &str| links.lookup_framework_export(prog, n);
        Ok(Self {
            nodes: g("__pui_NODES")?,
            nums: g("__pui_NUMS")?,
            vals: g("__pui_VALS")?,
            cap_nums: g("__pui_CAP_NUMS")?,
            cap_strs: g("__pui_CAP_STRS")?,
            loc_nums: g("__pui_LOC_NUMS")?,
            loc_strs: g("__pui_LOC_STRS")?,
            alloc_inst: g("__pui_allocInst")?,
            free_inst: g("__pui_freeInst")?,
            node_base: g("__pui_nodeBase")?,
            num_base: g("__pui_numBase")?,
            val_base: g("__pui_valBase")?,
            cap_num_base: g("__pui_capNumBase")?,
            cap_str_base: g("__pui_capStrBase")?,
            loc_num_base: g("__pui_locNumBase")?,
            loc_str_base: g("__pui_locStrBase")?,
            consume_inst_local_dirty: g("__pui_consumeInstLocalDirty")?,
            has_frame_local_dirty: g("__pui_hasFrameLocalDirty")?,
            defer_init: g("__pui_deferInit")?,
            mark_local_dirty: g("__pui_markLocalDirty")?,
            bind_event: g("__pui_bindEvent")?,
            set_debug_name: g("__pui_setNodeDebugName")?,
            set_focusable: g("__pui_setNodeFocusable")?,
            set_hit_rect: g("__pui_setNodeHitRect")?,
            create: g("__pui_create")?,
            destroy: g("__pui_destroy")?,
            insert: g("__pui_insert")?,
            remove: g("__pui_remove")?,
            style: g("__pui_style")?,
            style_id: g("__pui_styleId")?,
            prop: g("__pui_prop")?,
            text: g("__pui_text")?,
            image: g("__pui_image")?,
            record_binding_eval: g("__pui_recordBindingEval")?,
            get_overlay_root: g("__pui_getOverlayRoot")?,
            resolve_texture: g("__pui_resolveTextureHandle")?,
            reg_text_input: g("__pui_registerTextInput")?,
            unreg_text_input: g("__pui_unregisterTextInput")?,
            reg_scroll: g("__pui_registerScrollContainer")?,
            unreg_scroll: g("__pui_unregisterScrollContainer")?,
            push_focus_scope: g("__pui_pushFocusScope")?,
            pop_focus_scope: g("__pui_popFocusScope")?,
            alloc_region: g("__pui_allocRegion")?,
            free_region: g("__pui_freeRegion")?,
            region_parent: g("__pui_regionParent")?,
            region_anchor: g("__pui_regionAnchor")?,
            set_region_anchor: g("__pui_setRegionAnchor")?,
            region_set_fallback_node: g("__pui_regionSetFallbackNode")?,
            region_count: g("__pui_regionCount")?,
            region_inst: g("__pui_regionInst")?,
            region_node: g("__pui_regionNode")?,
            region_set_count: g("__pui_regionSetCount")?,
            region_set_slot: g("__pui_regionSetSlot")?,
            branch_begin: g("__pui_branchBegin")?,
            branch_record_mount: g("__pui_branchRecordMount")?,
            branch_inst: g("__pui_branchInst")?,
            branch_node: g("__pui_branchNode")?,
            branch_max_count: g("__pui_branchMaxCount")?,
            branch_pend_branch: g("__pui_branchPendingUnmountBranch")?,
            branch_pend_inst: g("__pui_branchPendingUnmountInst")?,
            branch_pend_node: g("__pui_branchPendingUnmountNode")?,
            for_stage_begin: g("__pui_forStageBegin")?,
            for_stage_end: g("__pui_forStageEnd")?,
            for_stage_reset: g("__pui_forStageReset")?,
            for_stage_num: g("__pui_forStageNum")?,
            for_stage_str: g("__pui_forStageStr")?,
            for_build_plan_num: g("__pui_forBuildPlanNum")?,
            for_build_plan_str: g("__pui_forBuildPlanStr")?,
            for_build_dirty_plan: g("__pui_forBuildDirtyPlan")?,
            for_plan_op: g("__pui_forPlanOp")?,
            for_plan_a: g("__pui_forPlanA")?,
            for_plan_b: g("__pui_forPlanB")?,
            for_plan_c: g("__pui_forPlanC")?,
            for_cursor_anchor: g("__pui_forCursorAnchor")?,
            for_record_mount: g("__pui_forRecordMount")?,
            for_record_mount_cursor: g("__pui_forRecordMountCursor")?,
            for_apply_move_cursor: g("__pui_forApplyMoveCursor")?,
            for_apply_keep_cursor: g("__pui_forApplyKeepCursor")?,
            stg_num: g("__pui_STG_NUM")?,
            stg_str: g("__pui_STG_STR")?,
            stg_orig: g("__pui_STG_ORIG")?,
            plan_words: g("__pui_PLAN_WORDS")?,
            reg_insts: g("__pui_REG_INSTS")?,
            reg_nodes: g("__pui_REG_NODES")?,
            reg_parent: g("__pui_REG_PARENT")?,
            begin_aot_msg: g("__pui_beginAotMessage")?,
            push_arg_num: g("__pui_pushArgNum")?,
            push_arg_bool: g("__pui_pushArgBool")?,
            push_arg_str: g("__pui_pushArgStr")?,
            commit_aot_msg: g("__pui_commitAotMessage")?,
            enqueue0: g("__pui_enqueue0")?,
            enqueue_aot_lens: g("__pui_enqueueAotLens")?,
            dispatch_generic: g("__pui_dispatch")?,
            sub_every: g("__pui_subEvery")?,
            sub_after: g("__pui_subAfter")?,
            sub_frame: g("__pui_subFrame")?,
            sub_button: g("__pui_subButton")?,
            sub_listen: g("__pui_subListen")?,
            sub_task: g("__pui_subTask")?,
            cost: g("__pui_COST")?,
            inst_nb: g("__pui_INST_NB")?,
            inst_qb: g("__pui_INST_QB")?,
            inst_vb: g("__pui_INST_VB")?,
            inst_cnb: g("__pui_INST_CNB")?,
            inst_csb: g("__pui_INST_CSB")?,
            inst_lnb: g("__pui_INST_LNB")?,
            inst_lsb: g("__pui_INST_LSB")?,
            frame_local_dirty: g("__pui_FRAME_LOCAL_DIRTY")?,
        })
    }
}

// ============================================================================
// Hoisted Event Handler Functions & Capture Slots (`Implementation §2.6`)
// ============================================================================

#[derive(Clone, Debug)]
struct HoistedEventGroup {
    group_id: i32,
    /// `(event_mask, (fn_name, bundle_local))` where each hoisted handler has signature
    /// `(inst, cnb, csb, lnb, lsb, a0, a1) => void`.
    arms: Vec<(i32, (String, u16))>,
}

// ============================================================================
// Lexical / Prop Substitution Environment During View Lowering
// ============================================================================

#[derive(Clone, Debug)]
enum LocalFieldSlot {
    Num { off: usize, is_bool: bool },
    Str { off: usize },
    Val { off: usize },
}

#[derive(Clone, Debug)]
enum BoundValue {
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
    /// Local slot `loc` inside the current `StackFnBuilder`.
    BuilderLocal {
        mount_loc: u16,
        patch_loc: u16,
        is_string: bool,
    },
    /// Component preamble local (`const x = ...`): stored in registers `(mount_loc, patch_loc)` on
    /// `owner_unit_id`, cached per-instance in `__pui_VALS[vBase + val_off]` (`D18`), and mirrored
    /// in `relay_bundle_loc` so nested region units (`<Show>`, `<For>`, `<Switch>`, etc.) can read it!
    PreambleLocal {
        owner_unit_id: usize,
        mount_loc: u16,
        patch_loc: u16,
        val_off: usize,
        relay_bundle_loc: u16,
        deps_d0: BTreeSet<ModelPath>,
    },
    /// Cached derived value in `__pui_VALS[vBase + val_off]`.
    ValSlot {
        val_off: usize,
    },
    /// Symbolic result of `const x = find(linearArr, predArrow)`: stores ONLY the matching integer
    /// index (`-1` if not found, `0..N-1` if found) so zero linear element structs ever enter a local!
    FoundLinearElem {
        mod_id: ModuleId,
        fn_id: FunctionId,
        arr_range: Range<usize>,
        env: Box<ViewEnv>,
        owner_unit_id: usize,
        mount_idx_loc: u16,
        patch_idx_loc: u16,
        relay_idx_bundle_loc: u16,
        deps_d0: BTreeSet<ModelPath>,
    },
    /// Component-local `local({ ... })` transient record fields on `instId`.
    LocalRecord {
        fields: BTreeMap<String, LocalFieldSlot>,
    },
    /// Inline expression slice from a caller module/function (e.g. `props.label` specialized at call site).
    CallerExpr {
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: Box<ViewEnv>,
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
        env: Box<ViewEnv>,
    },
    /// Props object mapping `prop_name -> BoundValue` when specializing a child component!
    PropsObject(BTreeMap<String, BoundValue>),
    /// Local slot on the hoisted event handler function currently being compiled (used when inlining prop callbacks).
    HandlerLocal(u16),
}

#[derive(Clone, Debug)]
enum ModelAccessStep {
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
enum SlotPayload {
    JsxChildren {
        mod_id: ModuleId,
        owner_fn: FunctionId,
        children: Vec<FrontEndJsxChild>,
        env: Box<ViewEnv>,
    },
    JsxNode {
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_id: usize,
        env: Box<ViewEnv>,
    },
    RenderArrow {
        mod_id: ModuleId,
        arrow_fn_id: FunctionId,
        env: Box<ViewEnv>,
    },
}

#[derive(Clone, Debug, Default)]
struct ViewEnv {
    /// Map `FunctionIr` parameter index `0..N` -> `BoundValue`.
    args: BTreeMap<u16, BoundValue>,
    /// Map `FunctionIr` local slot `0..N` -> `BoundValue`.
    locals: BTreeMap<u16, BoundValue>,
    /// Map `FunctionIr` closure variable index `0..N` -> `BoundValue` (for inline render arrows capturing outer locals/params!).
    closures: BTreeMap<u16, BoundValue>,
    /// Enclosing focus scope metadata (`scopeId`, `gridCols`).
    focus_scope_arg: Option<BoundValue>,
    focus_grid_cols: i32,
}

/// Active view unit under construction (`unmount` is synthesized purely from `ViewUnitPlan`).
struct UnitBuilders {
    unit_id: usize,
    comp_type_id: i32,
    mount_name: String,
    patch_name: String,
    unmount_name: String,
    mount: StackFnBuilder,
    patch: StackFnBuilder,
    /// Number of context args between `Arg(0)` (`m`) and `(parent, anchor)` / `(inst)`.
    ctx_arg_count: u16,
    ctx_arg_hints: Vec<(String, TsTypeHint)>,
    // `mount` locals
    m_inst: u16,
    m_nb: u16,
    m_qb: u16,
    m_vb: u16,
    m_cnb: u16,
    m_csb: u16,
    m_lnb: u16,
    m_lsb: u16,
    // `patch` locals
    p_nb: u16,
    p_qb: u16,
    p_vb: u16,
    p_cnb: u16,
    p_csb: u16,
    p_lnb: u16,
    p_lsb: u16,
    p_loc_dirty: u16,
    // Static slot counters on this unit's `instId`
    node_slots: usize,
    num_slots: usize,
    val_slots: usize,
    cap_num_slots: usize,
    cap_str_slots: usize,
    loc_num_slots: usize,
    loc_str_slots: usize,
    /// Accumulated Domain 0 read paths inside this unit (for subtree early-out!).
    read_paths_d0: BTreeSet<ModelPath>,
    has_local_state: bool,
    // `ViewUnitPlan` data (`Implementation §2.12`)
    plan_label: String,
    plan_nodes: Vec<PlannedNode>,
    plan_bindings: Vec<PlannedBinding>,
    plan_handlers: Vec<PlannedHandler>,
    plan_regions: Vec<PlannedRegion>,
    plan_child_units: Vec<PlannedChildUnit>,
    plan_registrations: Vec<PlannedRegistration>,
}

impl UnitBuilders {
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
    fn patch_inst_arg(&self) -> u16 {
        1 + self.ctx_arg_count
    }
}

// ============================================================================
// Main View Compiler Orchestrator
// ============================================================================

pub(crate) struct ViewCompiler<'a> {
    prog: &'a mut LinkedProgram,
    layout: &'a ModelLayout,
    summaries: &'a ProgramSummaries,
    dirty: &'a DirtyAllocation,
    dirty_slots: &'a mut DirtyRuntimeSlots,
    styles: &'a ProgramStyles,
    tx_out: &'a CompiledTransactions,
    lenses: &'a mut LensRegistry,
    linker: &'a mut ModuleIrLinker,
    links: &'a BundleModuleLinks,
    k: KernelLocals,
    schemas: Option<Rc<[TsStructSchema]>>,
    root_ty: ModelType,
    root_hint: TsTypeHint,
    last_mounted_inst_local: u16,
    root_inst_local: u16,
    host_encoding: HostEncoding,
    direct_host: Option<DirectHostLocals>,
    dirty_bits_enabled: bool,
    next_unit_id: usize,
    next_group_id: i32,
    event_groups: Vec<HoistedEventGroup>,
    fn_inits: Vec<(u16, u32)>,
    extra_closures: BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    obligations: Vec<OwnershipObligation>,
    view_plan: ViewPlan,
    last_finalized_unit_id: usize,
    /// `unit_id -> (unmount_fn_name, bundle_local)` for Plan-driven unmount synthesis.
    unit_unmount_fns: BTreeMap<usize, (String, u16)>,
    /// `(unit_id, region_num_slot) -> arr_regs_bundle_local` for `<For>` dirty-row unregister on unmount.
    list_region_arr_regs: BTreeMap<(usize, usize), u16>,
}

/// Compile all reachable views, hoisted handlers, and subscriptions into `StackFnBuilder` functions!
pub(crate) fn compile_views(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    dirty_slots: &mut DirtyRuntimeSlots,
    styles: &ProgramStyles,
    tx_out: &CompiledTransactions,
    lenses: &mut LensRegistry,
    linker: &mut ModuleIrLinker,
    links: &BundleModuleLinks,
    host_encoding: HostEncoding,
    dirty_bits_enabled: bool,
) -> Result<CompiledViews, String> {
    let k = KernelLocals::resolve(links, prog)?;
    let direct_host = if host_encoding == HostEncoding::Direct {
        Some(DirectHostLocals {
            style: linker
                .bundle
                .alloc_local(None, false, false, TsTypeHint::Unknown)?,
            prop: linker
                .bundle
                .alloc_local(None, false, false, TsTypeHint::Unknown)?,
            text: linker
                .bundle
                .alloc_local(None, false, false, TsTypeHint::Unknown)?,
        })
    } else {
        None
    };
    let last_mounted_inst_local = linker.bundle.alloc_local(
        Some("__pui_last_mounted_inst"),
        false,
        false,
        TsTypeHint::Number,
    )?;
    linker.bundle.push_i32(0);
    linker
        .bundle
        .emit(Instruction::PutLocal(last_mounted_inst_local));

    let root_inst_local =
        linker
            .bundle
            .alloc_local(Some("__pui_root_inst"), false, false, TsTypeHint::Number)?;
    linker.bundle.push_i32(0);
    linker.bundle.emit(Instruction::PutLocal(root_inst_local));

    let root_ty = layout
        .root_type
        .clone()
        .unwrap_or(ModelType::PermissivePlain);
    let root_hint = layout.ts_hint_for(&root_ty);
    let schemas = layout.shared_ts_schemas();

    // Pre-pass: inline `perceus-ui/nav` read helpers (`top`, `canPop`, `depth`) in all reachable components & helpers
    let mod_len = prog.modules.len();
    for mid in 0..mod_len {
        let fn_len = prog.modules[mid].tree.functions.len();
        for fid in 1..fn_len {
            let _ = inline_nav_read_helpers_in_fn(prog, mid, fid);
        }
    }

    let mut vc = ViewCompiler {
        prog,
        layout,
        summaries,
        dirty,
        dirty_slots,
        styles,
        tx_out,
        lenses,
        linker,
        links,
        k,
        schemas,
        root_ty,
        root_hint,
        last_mounted_inst_local,
        root_inst_local,
        host_encoding,
        direct_host,
        dirty_bits_enabled,
        next_unit_id: 1,
        next_group_id: 1,
        event_groups: Vec::new(),
        fn_inits: Vec::new(),
        extra_closures: BTreeMap::new(),
        obligations: Vec::new(),
        view_plan: ViewPlan::default(),
        last_finalized_unit_id: 0,
        unit_unmount_fns: BTreeMap::new(),
        list_region_arr_regs: BTreeMap::new(),
    };

    // 1. Compile root `view` component if present
    let mut root_mount_local = None;
    let mut root_direct_patch = None;
    let mut root_unmount_local = None;

    if let Some(app) = vc.prog.app.clone()
        && let Some(ResolvedSymbol::Component(root_cid)) = app.view_sym
    {
        let root_comp = vc.prog.components[root_cid].clone();
        let mut root_env = ViewEnv::default();
        root_env.args.insert(
            0,
            BoundValue::ModelPath {
                steps: Vec::new(),
                ty: Some(vc.root_ty.clone()),
                key_field: None,
            },
        );
        let ((m_name, m_loc), (p_name, p_loc), (_u_name, u_loc)) = vc.compile_component_unit(
            &root_comp.local_name,
            root_comp.module_id,
            root_comp.fn_id,
            root_comp.span,
            &[],
            &mut root_env,
            vc.dirty.component_root_subtree_masks.get(root_cid).cloned(),
            None,
            true,
        )?;
        vc.view_plan.root_unit_id = Some(vc.last_finalized_unit_id);

        // Wrap `root_mount(m)` -> `root_inst = last_mounted_inst` and `root_patch(m)` -> `patch(m, root_inst)` (`TreeBorrow`)!
        let entry_mount_loc = vc.linker.bundle.alloc_local(
            Some("__pui_view_mount"),
            false,
            false,
            TsTypeHint::Unknown,
        )?;
        let mut emb = StackFnBuilder::new(Some("__pui_view_mount"));
        emb.add_param("m", vc.root_hint)?;
        if let Some(dh) = vc.direct_host {
            // Refresh direct non-retaining host function handles (`ui.setStyle`, `ui.setProp`,
            // `ui.replaceText ?? ui.setText`) once per mount session (`E3`!).
            let gt_gcv = vc.linker.ensure_global("globalThis")?;
            let gt_cv = emb.capture_parent_global(gt_gcv, "globalThis")?;
            let hs_cv = emb.capture_parent_local(dh.style, "__pui_h_style", false, false)?;
            let hp_cv = emb.capture_parent_local(dh.prop, "__pui_h_prop", false, false)?;
            let ht_cv = emb.capture_parent_local(dh.text, "__pui_h_text", false, false)?;
            let ui_tmp = emb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
            let rt_tmp = emb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
            emb.emit(Instruction::GetVar(gt_cv));
            emb.get_field("ui")?;
            emb.emit(Instruction::PutLocal(ui_tmp));
            emb.emit(Instruction::GetLocal(ui_tmp));
            emb.get_field("setStyle")?;
            emb.emit(Instruction::PutVarRef(hs_cv));
            emb.emit(Instruction::GetLocal(ui_tmp));
            emb.get_field("setProp")?;
            emb.emit(Instruction::PutVarRef(hp_cv));
            emb.emit(Instruction::GetLocal(ui_tmp));
            emb.get_field("replaceText")?;
            emb.emit(Instruction::SetLocal(rt_tmp));
            emb.emit(Instruction::TypeOf);
            emb.push_str("function")?;
            emb.emit(Instruction::StrictEq);
            let use_set_text = emb.new_label();
            let text_done = emb.new_label();
            emb.emit_jump(JumpOp::IfFalse, use_set_text);
            emb.emit(Instruction::GetLocal(rt_tmp));
            emb.emit(Instruction::PutVarRef(ht_cv));
            emb.emit_jump(JumpOp::Goto, text_done);
            emb.bind_label(use_set_text)?;
            emb.emit(Instruction::GetLocal(ui_tmp));
            emb.get_field("setText")?;
            emb.emit(Instruction::PutVarRef(ht_cv));
            emb.bind_label(text_done)?;
        }
        let m_cv = emb.capture_parent_local(m_loc, &m_name, false, false)?;
        let lmi_cv = emb.capture_parent_local(
            vc.last_mounted_inst_local,
            "__pui_last_mounted_inst",
            false,
            false,
        )?;
        let ri_cv =
            emb.capture_parent_local(vc.root_inst_local, "__pui_root_inst", false, false)?;
        emb.emit(Instruction::GetVarRef(m_cv));
        emb.emit(Instruction::GetArg(0));
        emb.push_i32(1); // ROOT_NODE_ID = 1
        emb.push_i32(0); // anchor = 0
        emb.emit(Instruction::Call(3));
        emb.emit(Instruction::Drop);
        emb.emit(Instruction::GetVarRef(lmi_cv));
        emb.emit(Instruction::PutVarRef(ri_cv));
        emb.emit(Instruction::Undefined);
        emb.emit(Instruction::Return);
        let emb_uf = emb.finish("__pui_view.ts", vc.schemas.clone())?;
        let emb_c = vc.linker.bundle.add_child(emb_uf)?;
        vc.fn_inits.push((entry_mount_loc, emb_c));

        if vc.root_ty.is_linear_heap() {
            vc.obligations.push((
                "__pui_view_mount".to_owned(),
                root_comp.module_id,
                root_comp.span,
                false,
            ));
        }

        root_mount_local = Some(entry_mount_loc);
        root_direct_patch = Some((p_name, p_loc));
        root_unmount_local = Some(u_loc);
    }

    // 2. Compile `subscriptions(m, sub)` (`TreeBorrow`) if declared on `defineApp`
    let subs_fn_local = vc.compile_subscriptions_fn()?;

    // 3. Emit central hoisted event dispatcher `__pui_aot_dispatch_event(hid, inst, evMask, a0, a1)`
    let has_events = !vc.event_groups.is_empty();
    let event_dispatcher_local = vc.build_central_event_dispatcher()?;

    // 4. Shadow `ViewPlan` Verifier (`Implementation §2.12`)
    if let Err(violations) = verify_view_plan(&vc.view_plan, vc.dirty) {
        return Err(format!(
            "ViewPlan verification failed ({} violation(s)): {}",
            violations.len(),
            violations.join("; ")
        ));
    }

    Ok(CompiledViews {
        root_mount_local,
        root_direct_patch,
        root_unmount_local,
        subs_fn_local,
        event_dispatcher_local,
        has_events,
        last_mounted_inst_local,
        root_inst_local,
        fn_inits: vc.fn_inits,
        extra_module_closures: vc.extra_closures,
        ownership_obligations: vc.obligations,
        view_plan: vc.view_plan,
    })
}

// ============================================================================
// View Unit (`mount` / `patch` / `unmount`) Construction & JSX Lowering
// ============================================================================

struct UnitSlotPlaceholders {
    pc_nodes: usize,
    pc_nums: usize,
    pc_cap_nums: usize,
    pc_cap_strs: usize,
    pc_loc_nums: usize,
    pc_loc_strs: usize,
    pc_vals: usize,
    mount_loads_lbl: crate::engine::compiler::ui::emitter::LabelId,
    mount_body_lbl: crate::engine::compiler::ui::emitter::LabelId,
    p_inst_arg: u16,
    patch_guard_lbl: crate::engine::compiler::ui::emitter::LabelId,
    patch_body_lbl: crate::engine::compiler::ui::emitter::LabelId,
}

impl<'a> ViewCompiler<'a> {
    fn emit_bump_cost(
        b: &mut StackFnBuilder,
        cost_loc: u16,
        slot_idx: i32,
        delta: i32,
    ) -> Result<(), String> {
        let cv = b.capture_parent_local(cost_loc, "__pui_COST", true, true)?;
        b.emit(Instruction::GetVarRef(cv));
        b.push_i32(slot_idx);
        b.emit(Instruction::GetVarRef(cv));
        b.push_i32(slot_idx);
        b.emit(Instruction::GetArrayEl);
        b.push_i32(delta);
        b.emit(Instruction::Add);
        b.emit(Instruction::PutArrayEl);
        Ok(())
    }

    fn open_unit(
        &mut self,
        label: &str,
        ctx_arg_hints: &[(String, TsTypeHint)],
    ) -> Result<(UnitBuilders, UnitSlotPlaceholders), String> {
        let uid = self.next_unit_id;
        self.next_unit_id += 1;
        let mount_name = format!("$M{uid}");
        let patch_name = format!("$P{uid}");
        let unmount_name = format!("$U{uid}");
        let comp_type_id = (100 + uid) as i32;

        let mut mb = StackFnBuilder::new(Some(&mount_name));
        mb.add_param("m", self.root_hint)?;
        for (an, ah) in ctx_arg_hints {
            mb.add_param(an, *ah)?;
        }
        mb.add_param("p", TsTypeHint::Number)?;
        mb.add_param("a", TsTypeHint::Number)?;
        mb.set_return_hint(TsTypeHint::Number);

        let m_inst = mb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let m_nb = mb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let m_qb = mb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let m_vb = mb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let m_cnb = mb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let m_csb = mb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let m_lnb = mb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let m_lsb = mb.alloc_local(None, false, false, TsTypeHint::Number)?;

        // `inst = __pui_allocInst(compType, 0, nodes, nums, capNums, capStrs, locNums, locStrs, vals)`
        let alloc_cv =
            mb.capture_parent_local(self.k.alloc_inst, "__pui_allocInst", false, false)?;
        mb.emit(Instruction::GetVarRef(alloc_cv));
        mb.push_i32(comp_type_id);
        mb.push_i32(0);
        let pc_nodes = mb.emit_i32_placeholder();
        let pc_nums = mb.emit_i32_placeholder();
        let pc_cap_nums = mb.emit_i32_placeholder();
        let pc_cap_strs = mb.emit_i32_placeholder();
        let pc_loc_nums = mb.emit_i32_placeholder();
        let pc_loc_strs = mb.emit_i32_placeholder();
        let pc_vals = mb.emit_i32_placeholder();
        mb.emit(Instruction::Call(9));
        mb.emit(Instruction::PutLocal(m_inst));

        let mount_loads_lbl = mb.new_label();
        let mount_body_lbl = mb.new_label();
        mb.emit_jump(JumpOp::Goto, mount_loads_lbl);
        mb.bind_label(mount_body_lbl)?;

        // ---- `patch(m, [ctx..], inst)` ----
        let mut pb = StackFnBuilder::new(Some(&patch_name));
        pb.add_param("m", self.root_hint)?;
        for (an, ah) in ctx_arg_hints {
            pb.add_param(an, *ah)?;
        }
        let p_inst_arg = pb.add_param("i", TsTypeHint::Number)?;

        let p_nb = pb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let p_qb = pb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let p_vb = pb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let p_cnb = pb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let p_csb = pb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let p_lnb = pb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let p_lsb = pb.alloc_local(None, false, false, TsTypeHint::Number)?;
        let p_loc_dirty = pb.alloc_local(None, false, false, TsTypeHint::Number)?;

        let patch_guard_lbl = pb.new_label();
        let patch_body_lbl = pb.new_label();
        pb.emit_jump(JumpOp::Goto, patch_guard_lbl);
        pb.bind_label(patch_body_lbl)?;

        let unit = UnitBuilders {
            unit_id: uid,
            comp_type_id,
            mount_name,
            patch_name,
            unmount_name,
            mount: mb,
            patch: pb,
            ctx_arg_count: ctx_arg_hints.len() as u16,
            ctx_arg_hints: ctx_arg_hints.to_vec(),
            m_inst,
            m_nb,
            m_qb,
            m_vb,
            m_cnb,
            m_csb,
            m_lnb,
            m_lsb,
            p_nb,
            p_qb,
            p_vb,
            p_cnb,
            p_csb,
            p_lnb,
            p_lsb,
            p_loc_dirty,
            node_slots: 0,
            num_slots: 0,
            val_slots: 0,
            cap_num_slots: 0,
            cap_str_slots: 0,
            loc_num_slots: 0,
            loc_str_slots: 0,
            read_paths_d0: BTreeSet::new(),
            has_local_state: false,
            plan_label: label.to_owned(),
            plan_nodes: Vec::new(),
            plan_bindings: Vec::new(),
            plan_handlers: Vec::new(),
            plan_regions: Vec::new(),
            plan_child_units: Vec::new(),
            plan_registrations: Vec::new(),
        };
        let ph = UnitSlotPlaceholders {
            pc_nodes,
            pc_nums,
            pc_cap_nums,
            pc_cap_strs,
            pc_loc_nums,
            pc_loc_strs,
            pc_vals,
            mount_loads_lbl,
            mount_body_lbl,
            p_inst_arg,
            patch_guard_lbl,
            patch_body_lbl,
        };
        Ok((unit, ph))
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn finalize_unit(
        &mut self,
        mut unit: UnitBuilders,
        ph: UnitSlotPlaceholders,
        roots: &[MountRoot],
        mod_id: ModuleId,
        span: Span,
        override_subtree_mask: Option<DirtyMask>,
        report_name: &str,
        is_component: bool,
    ) -> Result<((String, u16), (String, u16), (String, u16)), String> {
        // 1. Finalize the unit's `ViewUnitPlan` FIRST (`Implementation §2.12`) so mount epilogue,
        //    patch guard, and the entire `unmount` function are emitted directly from the plan!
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

        let m_parent = unit.mount_parent_arg();
        let m_anchor = unit.mount_anchor_arg();
        let mut unit_plan = ViewUnitPlan {
            unit_id: unit.unit_id,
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
        // Unmount cleanups are derived structurally from `ViewUnitPlan` (1:1 symmetry by construction).
        unit_plan.emitted_cleanups = unit_plan.derive_expected_cleanups();

        // 2. Emit `mount` fragment-region wrapper, slot counts, and root handle return from `unit_plan`!
        let frag_reg_tmp = if let Some(rslot) = unit_plan.frag_region_num_slot {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let rsc_cv = unit.mount.capture_parent_local(
                self.k.region_set_count,
                "__pui_regionSetCount",
                false,
                false,
            )?;
            let rss_cv = unit.mount.capture_parent_local(
                self.k.region_set_slot,
                "__pui_regionSetSlot",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            unit.mount.emit(Instruction::GetArg(m_parent));
            unit.mount.emit(Instruction::GetArg(m_anchor));
            unit.mount.push_i32(unit_plan.roots.len() as i32);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, rslot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;
            unit.mount.emit(Instruction::GetVarRef(rsc_cv));
            unit.mount.emit(Instruction::GetLocal(reg_tmp));
            unit.mount.push_i32(unit_plan.roots.len() as i32);
            unit.mount.emit(Instruction::Call(2));
            unit.mount.emit(Instruction::Drop);
            for (idx, &root) in unit_plan.roots.iter().enumerate() {
                unit.mount.emit(Instruction::GetVarRef(rss_cv));
                unit.mount.emit(Instruction::GetLocal(reg_tmp));
                unit.mount.push_i32(idx as i32);
                unit.mount.push_i32(0);
                match root {
                    PlannedRoot::NodeSlot { slot, .. } | PlannedRoot::ChildHandleSlot(slot) => {
                        Self::emit_read_nodes_slot(&mut unit.mount, self.k.nodes, m_nb, slot)?;
                    }
                    PlannedRoot::RegionSlot(rs) => {
                        unit.mount.push_i32(0);
                        Self::emit_read_nums_slot(&mut unit.mount, self.k.nums, m_qb, rs)?;
                        unit.mount.push_i32(0);
                        unit.mount.emit(Instruction::BitOr);
                        unit.mount.emit(Instruction::Sub);
                    }
                }
                unit.mount.emit(Instruction::Call(4));
                unit.mount.emit(Instruction::Drop);
            }
            if let Some(PlannedRoot::RegionSlot(last_rs)) = unit_plan.roots.last().copied() {
                let sra_cv = unit.mount.capture_parent_local(
                    self.k.set_region_anchor,
                    "__pui_setRegionAnchor",
                    false,
                    false,
                )?;
                unit.mount.emit(Instruction::GetVarRef(sra_cv));
                Self::emit_read_nums_slot(&mut unit.mount, self.k.nums, m_qb, last_rs)?;
                unit.mount.push_i32(0);
                unit.mount.emit(Instruction::BitOr);
                unit.mount.push_i32(0);
                unit.mount.emit(Instruction::GetLocal(reg_tmp));
                unit.mount.push_i32(0x1000000);
                unit.mount.emit(Instruction::Add);
                unit.mount.emit(Instruction::Sub);
                unit.mount.emit(Instruction::Call(2));
                unit.mount.emit(Instruction::Drop);
            }
            Some(reg_tmp)
        } else {
            None
        };

        let sc = &unit_plan.slot_counts;
        unit.mount
            .patch_i32_placeholder(ph.pc_nodes, sc.nodes as i32);
        unit.mount.patch_i32_placeholder(ph.pc_nums, sc.nums as i32);
        unit.mount
            .patch_i32_placeholder(ph.pc_cap_nums, sc.cap_nums as i32);
        unit.mount
            .patch_i32_placeholder(ph.pc_cap_strs, sc.cap_strs as i32);
        unit.mount
            .patch_i32_placeholder(ph.pc_loc_nums, sc.loc_nums as i32);
        unit.mount
            .patch_i32_placeholder(ph.pc_loc_strs, sc.loc_strs as i32);
        unit.mount.patch_i32_placeholder(ph.pc_vals, sc.vals as i32);

        let lmi_cv = unit.mount.capture_parent_local(
            self.last_mounted_inst_local,
            "__pui_last_mounted_inst",
            false,
            false,
        )?;
        unit.mount.emit(Instruction::GetLocal(unit.m_inst));
        unit.mount.emit(Instruction::PutVarRef(lmi_cv));
        if let Some(reg_tmp) = frag_reg_tmp {
            unit.mount.push_i32(0);
            unit.mount.emit(Instruction::GetLocal(reg_tmp));
            unit.mount.emit(Instruction::Sub);
        } else {
            match unit_plan.roots.first().copied() {
                Some(PlannedRoot::NodeSlot { slot, .. } | PlannedRoot::ChildHandleSlot(slot)) => {
                    Self::emit_read_nodes_slot(&mut unit.mount, self.k.nodes, unit.m_nb, slot)?;
                }
                Some(PlannedRoot::RegionSlot(rslot)) => {
                    unit.mount.push_i32(0);
                    Self::emit_read_nums_slot(&mut unit.mount, self.k.nums, unit.m_qb, rslot)?;
                    unit.mount.push_i32(0);
                    unit.mount.emit(Instruction::BitOr);
                    unit.mount.emit(Instruction::Sub);
                }
                None => {
                    unit.mount.push_i32(0);
                }
            }
        }
        unit.mount.emit(Instruction::Return);

        // Emit `mount` base-array loads ONLY for base locals actually read by `unit.mount`!
        unit.mount.bind_label(ph.mount_loads_lbl)?;
        for (arr_loc, arr_name, dst_loc) in [
            (self.k.inst_nb, "__pui_INST_NB", unit.m_nb),
            (self.k.inst_qb, "__pui_INST_QB", unit.m_qb),
            (self.k.inst_vb, "__pui_INST_VB", unit.m_vb),
            (self.k.inst_cnb, "__pui_INST_CNB", unit.m_cnb),
            (self.k.inst_csb, "__pui_INST_CSB", unit.m_csb),
            (self.k.inst_lnb, "__pui_INST_LNB", unit.m_lnb),
            (self.k.inst_lsb, "__pui_INST_LSB", unit.m_lsb),
        ] {
            if unit.mount.reads_local(dst_loc) {
                let cv = unit
                    .mount
                    .capture_parent_local(arr_loc, arr_name, true, false)?;
                unit.mount.emit(Instruction::GetVarRef(cv));
                unit.mount.emit(Instruction::GetLocal(unit.m_inst));
                unit.mount.emit(Instruction::GetArrayEl);
                unit.mount.emit(Instruction::PutLocal(dst_loc));
            }
        }
        unit.mount.emit_jump(JumpOp::Goto, ph.mount_body_lbl);

        // 3. Emit `patch` subtree dirty-mask guard and base loads from `unit_plan`!
        unit.patch.emit(Instruction::Undefined);
        unit.patch.emit(Instruction::Return);

        let patch_loads_lbl = unit.patch.new_label();
        unit.patch.bind_label(ph.patch_guard_lbl)?;
        let fld_cv = unit.patch.capture_parent_local(
            self.k.frame_local_dirty,
            "__pui_FRAME_LOCAL_DIRTY",
            true,
            false,
        )?;
        if unit.has_local_state {
            let cld_cv = unit.patch.capture_parent_local(
                self.k.consume_inst_local_dirty,
                "__pui_consumeInstLocalDirty",
                false,
                false,
            )?;
            unit.patch.emit(Instruction::GetVarRef(cld_cv));
            unit.patch.emit(Instruction::GetArg(ph.p_inst_arg));
            unit.patch.emit(Instruction::Call(1));
            unit.patch.emit(Instruction::GetVarRef(fld_cv));
            unit.patch.emit(Instruction::BitOr);
        } else {
            unit.patch.emit(Instruction::GetVarRef(fld_cv));
        }
        unit.patch.emit(Instruction::PutLocal(unit.p_loc_dirty));

        if !self.dirty_bits_enabled || unit_plan.ctx_arg_count > 0 {
            // Row units inside `<For>` / `<Index>` are gated by the list reconciler / O(1) dirty-row plan.
        } else {
            unit.patch.emit(Instruction::GetLocal(unit.p_loc_dirty));
            unit.patch.push_i32(0);
            unit.patch.emit(Instruction::StrictNeq);
            unit.patch.emit_jump(JumpOp::IfTrue, patch_loads_lbl);

            self.emit_dirty_mask_jump_if_hit(
                &mut unit.patch,
                0,
                &unit_plan.subtree_mask,
                patch_loads_lbl,
            )?;
            unit.patch.emit(Instruction::Undefined);
            unit.patch.emit(Instruction::Return);
        }

        unit.patch.bind_label(patch_loads_lbl)?;
        for (arr_loc, arr_name, dst_loc) in [
            (self.k.inst_nb, "__pui_INST_NB", unit.p_nb),
            (self.k.inst_qb, "__pui_INST_QB", unit.p_qb),
            (self.k.inst_vb, "__pui_INST_VB", unit.p_vb),
            (self.k.inst_cnb, "__pui_INST_CNB", unit.p_cnb),
            (self.k.inst_csb, "__pui_INST_CSB", unit.p_csb),
            (self.k.inst_lnb, "__pui_INST_LNB", unit.p_lnb),
            (self.k.inst_lsb, "__pui_INST_LSB", unit.p_lsb),
        ] {
            if unit.patch.reads_local(dst_loc) {
                let cv = unit
                    .patch
                    .capture_parent_local(arr_loc, arr_name, true, false)?;
                unit.patch.emit(Instruction::GetVarRef(cv));
                unit.patch.emit(Instruction::GetArg(ph.p_inst_arg));
                unit.patch.emit(Instruction::GetArrayEl);
                unit.patch.emit(Instruction::PutLocal(dst_loc));
            }
        }
        unit.patch.emit_jump(JumpOp::Goto, ph.patch_body_lbl);

        // 4. Synthesize `unmount(inst, destroyRoot)` purely from `unit_plan.derive_expected_cleanups()`!
        let unmount_uf = self.emit_unit_unmount_from_plan(&unit.unmount_name, &unit_plan)?;

        let mount_uf = unit.mount.finish("__pui_view.ts", self.schemas.clone())?;
        let patch_uf = unit.patch.finish("__pui_view.ts", self.schemas.clone())?;

        let mount_loc = self
            .linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let patch_loc = self
            .linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let unmount_loc =
            self.linker
                .bundle
                .alloc_local(None, false, false, TsTypeHint::Unknown)?;

        let mc = self.linker.bundle.add_child(mount_uf)?;
        let pc = self.linker.bundle.add_child(patch_uf)?;
        let uc = self.linker.bundle.add_child(unmount_uf)?;
        self.fn_inits.push((mount_loc, mc));
        self.fn_inits.push((patch_loc, pc));
        self.fn_inits.push((unmount_loc, uc));

        if self.root_ty.is_linear_heap() {
            self.obligations
                .push((unit.mount_name.clone(), mod_id, span, false));
            self.obligations
                .push((unit.patch_name.clone(), mod_id, span, false));
        }

        self.unit_unmount_fns
            .insert(unit_plan.unit_id, (unit.unmount_name.clone(), unmount_loc));
        self.last_finalized_unit_id = unit_plan.unit_id;
        self.view_plan.units.push(unit_plan);

        Ok((
            (unit.mount_name, mount_loc),
            (unit.patch_name, patch_loc),
            (unit.unmount_name, unmount_loc),
        ))
    }

    /// Synthesize a unit's entire `unmount(inst, destroyRoot)` function purely from `ViewUnitPlan`
    /// (`Implementation §2.12`) so mount/unmount lifecycle symmetry holds by construction.
    fn emit_unit_unmount_from_plan(
        &self,
        unmount_name: &str,
        unit_plan: &ViewUnitPlan,
    ) -> Result<crate::engine::code::function::UnlinkedFunction, String> {
        let mut ub = StackFnBuilder::new(Some(unmount_name));
        ub.add_param("i", TsTypeHint::Number)?;
        ub.add_param("d", TsTypeHint::Number)?;
        let u_nb = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
        let u_qb = ub.alloc_local(None, false, false, TsTypeHint::Number)?;

        let skip_dead = ub.new_label();
        ub.emit(Instruction::GetArg(0));
        ub.push_i32(0);
        ub.emit(Instruction::Gt);
        ub.emit_jump(JumpOp::IfTrue, skip_dead);
        ub.emit(Instruction::Undefined);
        ub.emit(Instruction::Return);
        ub.bind_label(skip_dead)?;

        for (slots, arr_loc, arr_name, dst_loc) in [
            (
                unit_plan.slot_counts.nodes,
                self.k.inst_nb,
                "__pui_INST_NB",
                u_nb,
            ),
            (
                unit_plan.slot_counts.nums,
                self.k.inst_qb,
                "__pui_INST_QB",
                u_qb,
            ),
        ] {
            if slots > 0 {
                let cv = ub.capture_parent_local(arr_loc, arr_name, true, false)?;
                ub.emit(Instruction::GetVarRef(cv));
                ub.emit(Instruction::GetArg(0));
                ub.emit(Instruction::GetArrayEl);
                ub.emit(Instruction::PutLocal(dst_loc));
            }
        }

        // Index planned regions and child units by their slot for O(1) lookup while iterating cleanups
        let mut regions_by_slot: BTreeMap<usize, &PlannedRegion> = BTreeMap::new();
        for reg in &unit_plan.regions {
            regions_by_slot.insert(reg.region_num_slot, reg);
        }
        let mut children_by_slot: BTreeMap<usize, &PlannedChildUnit> = BTreeMap::new();
        for ch in &unit_plan.child_units {
            children_by_slot.insert(ch.inst_num_slot, ch);
        }

        let mut destroyable_root_slots: Vec<usize> = Vec::new();
        for cleanup in &unit_plan.emitted_cleanups {
            match *cleanup {
                PlannedCleanup::TextInputNode { node_slot } => {
                    let unreg_cv = ub.capture_parent_local(
                        self.k.unreg_text_input,
                        "__pui_unregisterTextInput",
                        false,
                        false,
                    )?;
                    ub.emit(Instruction::GetVarRef(unreg_cv));
                    Self::emit_read_nodes_slot(&mut ub, self.k.nodes, u_nb, node_slot)?;
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::Drop);
                }
                PlannedCleanup::ScrollNode { node_slot } => {
                    let unreg_cv = ub.capture_parent_local(
                        self.k.unreg_scroll,
                        "__pui_unregisterScrollContainer",
                        false,
                        false,
                    )?;
                    ub.emit(Instruction::GetVarRef(unreg_cv));
                    Self::emit_read_nodes_slot(&mut ub, self.k.nodes, u_nb, node_slot)?;
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::Drop);
                }
                PlannedCleanup::PopFocusScope { scope_num_slot } => {
                    let pop_cv = ub.capture_parent_local(
                        self.k.pop_focus_scope,
                        "__pui_popFocusScope",
                        false,
                        false,
                    )?;
                    let skip_p = ub.new_label();
                    let sc_tmp = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                    Self::emit_read_nums_slot(&mut ub, self.k.nums, u_qb, scope_num_slot)?;
                    ub.push_i32(0);
                    ub.emit(Instruction::BitOr);
                    ub.emit(Instruction::SetLocal(sc_tmp));
                    ub.push_i32(0);
                    ub.emit(Instruction::Gt);
                    ub.emit_jump(JumpOp::IfFalse, skip_p);
                    ub.emit(Instruction::GetVarRef(pop_cv));
                    ub.emit(Instruction::GetLocal(sc_tmp));
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::Drop);
                    ub.bind_label(skip_p)?;
                }
                PlannedCleanup::ChildUnit {
                    inst_num_slot,
                    always_destroy_host,
                } => {
                    let Some(child) = children_by_slot.get(&inst_num_slot) else {
                        continue;
                    };
                    let Some((uf_name, uf_loc)) = self.unit_unmount_fns.get(&child.child_unit_id)
                    else {
                        return Err(format!(
                            "ViewPlan unmount: missing unmount fn for child unit {}",
                            child.child_unit_id
                        ));
                    };
                    let ci_tmp = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                    let skip_ci = ub.new_label();
                    Self::emit_read_nums_slot(&mut ub, self.k.nums, u_qb, inst_num_slot)?;
                    ub.push_i32(0);
                    ub.emit(Instruction::BitOr);
                    ub.emit(Instruction::SetLocal(ci_tmp));
                    ub.push_i32(0);
                    ub.emit(Instruction::Gt);
                    ub.emit_jump(JumpOp::IfFalse, skip_ci);
                    let uf_cv = ub.capture_parent_local(*uf_loc, uf_name, false, false)?;
                    ub.emit(Instruction::GetVarRef(uf_cv));
                    ub.emit(Instruction::GetLocal(ci_tmp));
                    if always_destroy_host {
                        ub.push_i32(1);
                    } else {
                        ub.emit(Instruction::GetArg(1));
                    }
                    ub.emit(Instruction::Call(2));
                    ub.emit(Instruction::Drop);
                    ub.bind_label(skip_ci)?;
                }
                PlannedCleanup::BranchRegion {
                    region_num_slot, ..
                } => {
                    let Some(reg) = regions_by_slot.get(&region_num_slot) else {
                        continue;
                    };
                    let reg_tmp = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                    let skip_r = ub.new_label();
                    Self::emit_read_nums_slot(&mut ub, self.k.nums, u_qb, region_num_slot)?;
                    ub.push_i32(0);
                    ub.emit(Instruction::BitOr);
                    ub.emit(Instruction::SetLocal(reg_tmp));
                    ub.push_i32(0);
                    ub.emit(Instruction::Gt);
                    ub.emit_jump(JumpOp::IfFalse, skip_r);

                    let bi_cv = ub.capture_parent_local(
                        self.k.branch_inst,
                        "__pui_branchInst",
                        false,
                        false,
                    )?;
                    for (b_idx, uid_opt) in reg.child_unit_ids.iter().enumerate() {
                        let Some(cid) = uid_opt else {
                            continue;
                        };
                        let Some((uf_name, uf_loc)) = self.unit_unmount_fns.get(cid) else {
                            return Err(format!(
                                "ViewPlan unmount: missing unmount fn for branch unit {cid}"
                            ));
                        };
                        let b_inst_tmp = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                        let skip_b = ub.new_label();
                        ub.emit(Instruction::GetVarRef(bi_cv));
                        ub.emit(Instruction::GetLocal(reg_tmp));
                        ub.push_i32(b_idx as i32);
                        ub.emit(Instruction::Call(2));
                        ub.emit(Instruction::SetLocal(b_inst_tmp));
                        ub.push_i32(0);
                        ub.emit(Instruction::Gt);
                        ub.emit_jump(JumpOp::IfFalse, skip_b);

                        let uf_cv = ub.capture_parent_local(*uf_loc, uf_name, false, false)?;
                        ub.emit(Instruction::GetVarRef(uf_cv));
                        ub.emit(Instruction::GetLocal(b_inst_tmp));
                        // Always pass `1` so detached `keepAlive` branches ALSO destroy their host subtrees!
                        ub.push_i32(1);
                        ub.emit(Instruction::Call(2));
                        ub.emit(Instruction::Drop);
                        ub.bind_label(skip_b)?;
                    }

                    let fr_cv = ub.capture_parent_local(
                        self.k.free_region,
                        "__pui_freeRegion",
                        false,
                        false,
                    )?;
                    ub.emit(Instruction::GetVarRef(fr_cv));
                    ub.emit(Instruction::GetLocal(reg_tmp));
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::Drop);
                    ub.bind_label(skip_r)?;
                }
                PlannedCleanup::ListRegion { region_num_slot } => {
                    let Some(reg) = regions_by_slot.get(&region_num_slot) else {
                        continue;
                    };
                    let Some(Some(row_uid)) = reg.child_unit_ids.first() else {
                        continue;
                    };
                    let Some((ru_name, ru_loc)) = self.unit_unmount_fns.get(row_uid) else {
                        return Err(format!(
                            "ViewPlan unmount: missing unmount fn for row unit {row_uid}"
                        ));
                    };
                    let always_destroy_host = matches!(reg.parent, PlannedParent::OverlayRoot);
                    let arr_regs_bundle_local = self
                        .list_region_arr_regs
                        .get(&(unit_plan.unit_id, region_num_slot))
                        .copied();

                    let reg_tmp = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                    let skip_r = ub.new_label();
                    Self::emit_read_nums_slot(&mut ub, self.k.nums, u_qb, region_num_slot)?;
                    ub.push_i32(0);
                    ub.emit(Instruction::BitOr);
                    ub.emit(Instruction::SetLocal(reg_tmp));
                    ub.push_i32(0);
                    ub.emit(Instruction::Gt);
                    ub.emit_jump(JumpOp::IfFalse, skip_r);

                    if let Some(regs_loc) = arr_regs_bundle_local {
                        let regs_cv =
                            ub.capture_parent_local(regs_loc, "__pui_arr_regs", false, false)?;
                        let idx_t = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                        let skip_rm = ub.new_label();
                        ub.emit(Instruction::GetVarRef(regs_cv));
                        ub.get_field2("indexOf")?;
                        ub.emit(Instruction::GetLocal(reg_tmp));
                        ub.emit(Instruction::CallMethod(1));
                        ub.emit(Instruction::SetLocal(idx_t));
                        ub.push_i32(0);
                        ub.emit(Instruction::Gte);
                        ub.emit_jump(JumpOp::IfFalse, skip_rm);
                        ub.emit(Instruction::GetVarRef(regs_cv));
                        ub.get_field2("splice")?;
                        ub.emit(Instruction::GetLocal(idx_t));
                        ub.push_i32(1);
                        ub.emit(Instruction::CallMethod(2));
                        ub.emit(Instruction::Drop);
                        ub.bind_label(skip_rm)?;
                    }

                    let rc_cv = ub.capture_parent_local(
                        self.k.region_count,
                        "__pui_regionCount",
                        false,
                        false,
                    )?;
                    let ri_cv = ub.capture_parent_local(
                        self.k.region_inst,
                        "__pui_regionInst",
                        false,
                        false,
                    )?;
                    let ru_cv = ub.capture_parent_local(*ru_loc, ru_name, false, false)?;
                    let i_t = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                    let n_t = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                    ub.push_i32(0);
                    ub.emit(Instruction::PutLocal(i_t));
                    ub.emit(Instruction::GetVarRef(rc_cv));
                    ub.emit(Instruction::GetLocal(reg_tmp));
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::PutLocal(n_t));
                    let ltop = ub.new_label();
                    let lend = ub.new_label();
                    ub.bind_label(ltop)?;
                    ub.emit(Instruction::GetLocal(i_t));
                    ub.emit(Instruction::GetLocal(n_t));
                    ub.emit(Instruction::Lt);
                    ub.emit_jump(JumpOp::IfFalse, lend);
                    ub.emit(Instruction::GetVarRef(ru_cv));
                    ub.emit(Instruction::GetVarRef(ri_cv));
                    ub.emit(Instruction::GetLocal(reg_tmp));
                    ub.emit(Instruction::GetLocal(i_t));
                    ub.emit(Instruction::Call(2));
                    if always_destroy_host {
                        ub.push_i32(1);
                    } else {
                        ub.emit(Instruction::GetArg(1));
                    }
                    ub.emit(Instruction::Call(2));
                    ub.emit(Instruction::Drop);
                    ub.emit(Instruction::GetLocal(i_t));
                    ub.push_i32(1);
                    ub.emit(Instruction::Add);
                    ub.emit(Instruction::PutLocal(i_t));
                    ub.emit_jump(JumpOp::Goto, ltop);
                    ub.bind_label(lend)?;

                    let fr_cv = ub.capture_parent_local(
                        self.k.free_region,
                        "__pui_freeRegion",
                        false,
                        false,
                    )?;
                    ub.emit(Instruction::GetVarRef(fr_cv));
                    ub.emit(Instruction::GetLocal(reg_tmp));
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::Drop);
                    ub.bind_label(skip_r)?;
                }
                PlannedCleanup::FreeRegion { region_num_slot } => {
                    let reg_tmp = ub.alloc_local(None, false, false, TsTypeHint::Number)?;
                    let skip_r = ub.new_label();
                    Self::emit_read_nums_slot(&mut ub, self.k.nums, u_qb, region_num_slot)?;
                    ub.push_i32(0);
                    ub.emit(Instruction::BitOr);
                    ub.emit(Instruction::SetLocal(reg_tmp));
                    ub.push_i32(0);
                    ub.emit(Instruction::Gt);
                    ub.emit_jump(JumpOp::IfFalse, skip_r);
                    let fr_cv = ub.capture_parent_local(
                        self.k.free_region,
                        "__pui_freeRegion",
                        false,
                        false,
                    )?;
                    ub.emit(Instruction::GetVarRef(fr_cv));
                    ub.emit(Instruction::GetLocal(reg_tmp));
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::Drop);
                    ub.bind_label(skip_r)?;
                }
                PlannedCleanup::DestroyNode {
                    node_slot,
                    always: true,
                } => {
                    let dest_cv =
                        ub.capture_parent_local(self.k.destroy, "__pui_destroy", false, false)?;
                    ub.emit(Instruction::GetVarRef(dest_cv));
                    Self::emit_read_nodes_slot(&mut ub, self.k.nodes, u_nb, node_slot)?;
                    ub.emit(Instruction::Call(1));
                    ub.emit(Instruction::Drop);
                }
                PlannedCleanup::DestroyNode {
                    node_slot,
                    always: false,
                } => {
                    destroyable_root_slots.push(node_slot);
                }
            }
        }

        if !destroyable_root_slots.is_empty() {
            let skip_destroy = ub.new_label();
            ub.emit(Instruction::GetArg(1));
            ub.push_i32(0);
            ub.emit(Instruction::StrictEq);
            ub.emit_jump(JumpOp::IfTrue, skip_destroy);

            let dest_cv = ub.capture_parent_local(self.k.destroy, "__pui_destroy", false, false)?;
            for &rslot in &destroyable_root_slots {
                ub.emit(Instruction::GetVarRef(dest_cv));
                Self::emit_read_nodes_slot(&mut ub, self.k.nodes, u_nb, rslot)?;
                ub.emit(Instruction::Call(1));
                ub.emit(Instruction::Drop);
            }
            ub.bind_label(skip_destroy)?;
        }

        let free_cv = ub.capture_parent_local(self.k.free_inst, "__pui_freeInst", false, false)?;
        ub.emit(Instruction::GetVarRef(free_cv));
        ub.emit(Instruction::GetArg(0));
        ub.emit(Instruction::Call(1));
        ub.emit(Instruction::Drop);
        ub.emit(Instruction::Undefined);
        ub.emit(Instruction::Return);

        ub.finish("__pui_view.ts", self.schemas.clone())
    }

    fn emit_read_nodes_slot(
        b: &mut StackFnBuilder,
        nodes_loc: u16,
        nb_local: u16,
        slot: usize,
    ) -> Result<(), String> {
        let cv = b.capture_parent_local(nodes_loc, "__pui_NODES", true, false)?;
        b.emit(Instruction::GetVarRef(cv));
        b.emit(Instruction::GetLocal(nb_local));
        if slot > 0 {
            b.push_i32(slot as i32);
            b.emit(Instruction::Add);
        }
        b.emit(Instruction::GetArrayEl);
        Ok(())
    }

    fn emit_write_nodes_slot(
        b: &mut StackFnBuilder,
        nodes_loc: u16,
        nb_local: u16,
        slot: usize,
        emit_val: impl FnOnce(&mut StackFnBuilder) -> Result<(), String>,
    ) -> Result<(), String> {
        let cv = b.capture_parent_local(nodes_loc, "__pui_NODES", true, false)?;
        b.emit(Instruction::GetVarRef(cv));
        b.emit(Instruction::GetLocal(nb_local));
        if slot > 0 {
            b.push_i32(slot as i32);
            b.emit(Instruction::Add);
        }
        emit_val(b)?;
        b.emit(Instruction::PutArrayEl);
        Ok(())
    }

    fn emit_read_nums_slot(
        b: &mut StackFnBuilder,
        nums_loc: u16,
        qb_local: u16,
        slot: usize,
    ) -> Result<(), String> {
        let cv = b.capture_parent_local(nums_loc, "__pui_NUMS", true, false)?;
        b.emit(Instruction::GetVarRef(cv));
        b.emit(Instruction::GetLocal(qb_local));
        if slot > 0 {
            b.push_i32(slot as i32);
            b.emit(Instruction::Add);
        }
        b.emit(Instruction::GetArrayEl);
        Ok(())
    }

    fn emit_write_nums_slot(
        b: &mut StackFnBuilder,
        nums_loc: u16,
        qb_local: u16,
        slot: usize,
        emit_val: impl FnOnce(&mut StackFnBuilder) -> Result<(), String>,
    ) -> Result<(), String> {
        let cv = b.capture_parent_local(nums_loc, "__pui_NUMS", true, false)?;
        b.emit(Instruction::GetVarRef(cv));
        b.emit(Instruction::GetLocal(qb_local));
        if slot > 0 {
            b.push_i32(slot as i32);
            b.emit(Instruction::Add);
        }
        emit_val(b)?;
        b.emit(Instruction::PutArrayEl);
        Ok(())
    }

    fn emit_read_vals_slot(
        b: &mut StackFnBuilder,
        vals_loc: u16,
        vb_local: u16,
        slot: usize,
    ) -> Result<(), String> {
        let cv = b.capture_parent_local(vals_loc, "__pui_VALS", true, true)?;
        b.emit(Instruction::GetVarRef(cv));
        b.emit(Instruction::GetLocal(vb_local));
        if slot > 0 {
            b.push_i32(slot as i32);
            b.emit(Instruction::Add);
        }
        b.emit(Instruction::GetArrayEl);
        Ok(())
    }

    fn emit_write_vals_slot(
        b: &mut StackFnBuilder,
        vals_loc: u16,
        vb_local: u16,
        slot: usize,
        emit_val: impl FnOnce(&mut StackFnBuilder) -> Result<(), String>,
    ) -> Result<(), String> {
        let cv = b.capture_parent_local(vals_loc, "__pui_VALS", true, true)?;
        b.emit(Instruction::GetVarRef(cv));
        b.emit(Instruction::GetLocal(vb_local));
        if slot > 0 {
            b.push_i32(slot as i32);
            b.emit(Instruction::Add);
        }
        emit_val(b)?;
        b.emit(Instruction::PutArrayEl);
        Ok(())
    }

    fn emit_dirty_mask_jump_if_hit(
        &self,
        b: &mut StackFnBuilder,
        dom_id: usize,
        mask: &DirtyMask,
        target_lbl: crate::engine::compiler::ui::emitter::LabelId,
    ) -> Result<(), String> {
        let Some(words) = self.dirty_slots.domain_words.get(dom_id) else {
            return Ok(());
        };
        for (w_idx, &bits) in mask.words.iter().enumerate() {
            if bits == 0 {
                continue;
            }
            let Some(&w_loc) = words.get(w_idx) else {
                continue;
            };
            let wname = format!("__pui_d{dom_id}_w{w_idx}");
            let cv = b.capture_parent_local(w_loc, &wname, false, false)?;
            b.emit(Instruction::GetVarRef(cv));
            b.push_i32(bits as i32);
            b.emit(Instruction::BitAnd);
            b.push_i32(0);
            b.emit(Instruction::StrictNeq);
            b.emit_jump(JumpOp::IfTrue, target_lbl);
        }
        Ok(())
    }

    /// Compile a component function `(mod_id, fn_id)` into a standalone `(mount, patch, unmount)` unit.
    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn compile_component_unit(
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
    ) -> Result<((String, u16), (String, u16), (String, u16)), String> {
        let (mut unit, ph) = self.open_unit(label, ctx_arg_hints)?;
        let m_parent = unit.mount_parent_arg();
        let m_anchor = unit.mount_anchor_arg();
        let roots = self.emit_function_jsx_body(
            &mut unit,
            mod_id,
            fn_id,
            env,
            ParentTarget::UnitArg(m_parent),
            AnchorTarget::UnitArg(m_anchor),
        )?;
        self.emit_link_sibling_anchors(&mut unit, &roots, AnchorTarget::UnitArg(m_anchor))?;
        if let Some(pr) = parent_reads {
            pr.extend(unit.read_paths_d0.iter().cloned());
        }
        self.finalize_unit(
            unit,
            ph,
            &roots,
            mod_id,
            span,
            override_subtree_mask,
            label,
            is_app_component,
        )
    }

    /// Compile a single JSX node or child list into a standalone `(mount, patch, unmount)` unit
    /// (used for `<Show>`, `<Switch>`, `<For>`, `<Index>`, `<Defer>`, `<ErrorBoundary>` branches & rows).
    #[allow(clippy::type_complexity)]
    fn compile_jsx_payload_unit(
        &mut self,
        label: &str,
        payload: &SlotPayload,
        ctx_arg_hints: &[(String, TsTypeHint)],
        extra_bindings: &[(u16, BoundValue)],
        span: Span,
        parent_reads: &mut BTreeSet<ModelPath>,
    ) -> Result<((String, u16), (String, u16), (String, u16)), String> {
        let (mut unit, ph) = self.open_unit(label, ctx_arg_hints)?;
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
                let rs = self.emit_jsx_node(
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
                let rs = self.emit_jsx_children_list(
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
                let mut sub_env = self.derive_child_closure_env(*mod_id, *arrow_fn_id, env);
                for (a, bv) in extra_bindings {
                    sub_env.args.insert(*a, bv.clone());
                }
                let rs = self.emit_function_jsx_body(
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
        self.emit_link_sibling_anchors(&mut unit, &roots, AnchorTarget::UnitArg(m_anchor))?;

        parent_reads.extend(unit.read_paths_d0.iter().cloned());
        self.finalize_unit(unit, ph, &roots, mod_id, span, None, label, false)
    }

    fn derive_child_closure_env(
        &self,
        mod_id: ModuleId,
        child_fn_id: FunctionId,
        parent_env: &ViewEnv,
    ) -> ViewEnv {
        let mut child_env = ViewEnv {
            args: BTreeMap::new(),
            locals: BTreeMap::new(),
            closures: BTreeMap::new(),
            focus_scope_arg: parent_env.focus_scope_arg.clone(),
            focus_grid_cols: parent_env.focus_grid_cols,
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
}

#[derive(Clone, Copy, Debug)]
enum ParentTarget {
    UnitArg(u16),
    NodeSlot(usize),
    OverlayRoot,
}

impl ParentTarget {
    fn to_planned(self) -> PlannedParent {
        match self {
            Self::UnitArg(_) => PlannedParent::UnitArg,
            Self::NodeSlot(s) => PlannedParent::NodeSlot(s),
            Self::OverlayRoot => PlannedParent::OverlayRoot,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum AnchorTarget {
    UnitArg(u16),
    Zero,
    NodeSlot(usize),
    NegRegionSlot(usize),
}

impl AnchorTarget {
    fn to_planned(self) -> PlannedAnchor {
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
enum MountRoot {
    NodeSlot {
        slot: usize,
        destroy_on_unmount: bool,
    },
    RegionSlot(usize),
    ChildHandleSlot(usize),
}

impl MountRoot {
    fn to_planned(self) -> PlannedRoot {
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
enum DirectTextChunk {
    Static(String),
    Expr(Range<usize>),
    Cond {
        cond: Range<usize>,
        then_parts: Vec<DirectTextChunk>,
        else_parts: Vec<DirectTextChunk>,
    },
}

impl<'a> ViewCompiler<'a> {
    fn emit_push_parent(
        &self,
        b: &mut StackFnBuilder,
        nb_local: u16,
        target: ParentTarget,
    ) -> Result<(), String> {
        match target {
            ParentTarget::UnitArg(a) => b.emit(Instruction::GetArg(a)),
            ParentTarget::NodeSlot(s) => {
                Self::emit_read_nodes_slot(b, self.k.nodes, nb_local, s)?;
            }
            ParentTarget::OverlayRoot => {
                let cv = b.capture_parent_local(
                    self.k.get_overlay_root,
                    "__pui_getOverlayRoot",
                    false,
                    false,
                )?;
                b.emit(Instruction::GetVarRef(cv));
                b.emit(Instruction::Call(0));
            }
        }
        Ok(())
    }

    fn emit_push_anchor_ext(
        &self,
        b: &mut StackFnBuilder,
        nb_local: u16,
        qb_local: u16,
        target: AnchorTarget,
    ) -> Result<(), String> {
        match target {
            AnchorTarget::UnitArg(a) => b.emit(Instruction::GetArg(a)),
            AnchorTarget::Zero => b.push_i32(0),
            AnchorTarget::NodeSlot(s) => {
                Self::emit_read_nodes_slot(b, self.k.nodes, nb_local, s)?;
            }
            AnchorTarget::NegRegionSlot(rs) => {
                b.push_i32(0);
                Self::emit_read_nums_slot(b, self.k.nums, qb_local, rs)?;
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::Sub);
            }
        }
        Ok(())
    }

    fn emit_push_anchor(&self, b: &mut StackFnBuilder, target: AnchorTarget) {
        match target {
            AnchorTarget::UnitArg(a) => b.emit(Instruction::GetArg(a)),
            AnchorTarget::Zero | AnchorTarget::NodeSlot(_) | AnchorTarget::NegRegionSlot(_) => {
                b.push_i32(0)
            }
        }
    }

    /// Link each dynamic `MountRoot::RegionSlot` in `siblings` to its next lexical sibling
    /// (`NodeSlot`/`ChildHandleSlot` or `-RegionSlot`, ending with `tail_anchor`) so future
    /// branch switches and list insertions always mount in exact lexical sibling order!
    fn emit_link_sibling_anchors(
        &self,
        unit: &mut UnitBuilders,
        siblings: &[MountRoot],
        tail_anchor: AnchorTarget,
    ) -> Result<(), String> {
        let has_non_tail_region = siblings.iter().enumerate().any(|(i, s)| {
            matches!(s, MountRoot::RegionSlot(_))
                && (i + 1 < siblings.len() || !matches!(tail_anchor, AnchorTarget::Zero))
        });
        if !has_non_tail_region {
            return Ok(());
        }
        let sra_cv = unit.mount.capture_parent_local(
            self.k.set_region_anchor,
            "__pui_setRegionAnchor",
            false,
            false,
        )?;
        let m_nb = unit.m_nb;
        let m_qb = unit.m_qb;
        let mut next_anc = tail_anchor;
        for &sib in siblings.iter().rev() {
            match sib {
                MountRoot::RegionSlot(rslot) => {
                    if !matches!(next_anc, AnchorTarget::Zero) {
                        unit.mount.emit(Instruction::GetVarRef(sra_cv));
                        Self::emit_read_nums_slot(&mut unit.mount, self.k.nums, m_qb, rslot)?;
                        unit.mount.push_i32(0);
                        unit.mount.emit(Instruction::BitOr);
                        self.emit_push_anchor_ext(&mut unit.mount, m_nb, m_qb, next_anc)?;
                        unit.mount.emit(Instruction::Call(2));
                        unit.mount.emit(Instruction::Drop);
                        if let Some(reg) = unit
                            .plan_regions
                            .iter_mut()
                            .rev()
                            .find(|r| r.region_num_slot == rslot)
                        {
                            reg.anchor = next_anc.to_planned();
                        }
                    }
                    next_anc = AnchorTarget::NegRegionSlot(rslot);
                }
                MountRoot::NodeSlot { slot, .. } | MountRoot::ChildHandleSlot(slot) => {
                    next_anc = AnchorTarget::NodeSlot(slot);
                }
            }
        }
        Ok(())
    }

    /// Map declared parameters (`0..N`) of `(mod_id, fn_id)` that are stored in `BindingStorage::Local(loc)`
    /// into `env.locals` so body IR reading `GetLocal(param_loc)` resolves seamlessly!
    fn bind_function_param_locals(&self, mod_id: ModuleId, fn_id: FunctionId, env: &mut ViewEnv) {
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
    fn extract_props_destructuring_bindings(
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
                                env: Box::new(env.clone()),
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

    /// Lower a component or render-prop arrow body `(mod_id, fn_id)` into `unit` under `(parent, anchor)`.
    /// Supports both single-return JSX components and multi-return (`if`/`switch`) JSX components!
    fn emit_function_jsx_body(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        fn_id: FunctionId,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        self.bind_function_param_locals(mod_id, fn_id, env);

        // Locate all top-level `IrOp::UiJsx(node_id)` immediately followed by `Instruction::Return`!
        let (return_jsx_sites, param_init_end) = {
            let tree = &self.prog.modules[mod_id].tree;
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
            // Render-prop forwarding arrow or component body without a direct literal `<Elem/>`
            // (e.g. `{() => props.children(entry.route)}` in `Stack`): check if the returned
            // expression invokes a `SlotTemplate`!
            let ret_pos = self.prog.modules[mod_id].tree.functions[fn_id]
                .ops
                .iter()
                .rposition(|s| matches!(s.op, IrOp::Bytecode(Instruction::Return)));
            if let Some(rp) = ret_pos
                && rp > param_init_end
            {
                let trimmed = self.trim_ir_range(mod_id, fn_id, param_init_end..rp);
                if !trimmed.is_empty()
                    && let Some(slot_res) = self.try_emit_slot_invocation(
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
                self.emit_preamble_statements(unit, mod_id, fn_id, param_init_end..jsx_start, env)?;
            }
            return self.emit_jsx_node(unit, mod_id, fn_id, jsx_node_id, env, parent, anchor);
        }

        // Multi-return (`if` / `switch`) component: emit preamble before first control-flow/JSX return,
        // compile each `return <Branch_k/>` into a branch unit, and drive via `__pui_branchBegin`!
        let first_jsx_start = return_jsx_sites[0].0;
        let preamble_end =
            self.find_safe_preamble_end(mod_id, fn_id, param_init_end, first_jsx_start);
        if preamble_end > param_init_end {
            self.emit_preamble_statements(unit, mod_id, fn_id, param_init_end..preamble_end, env)?;
        }

        let span = self.prog.modules[mod_id].tree.functions[fn_id].source.span;
        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let mut branch_units = Vec::with_capacity(return_jsx_sites.len());
        let mut branch_unit_ids: Vec<Option<usize>> = Vec::with_capacity(return_jsx_sites.len());
        for (b_idx, &(_, _, jsx_node_id)) in return_jsx_sites.iter().enumerate() {
            let payload = SlotPayload::JsxNode {
                mod_id,
                owner_fn: fn_id,
                node_id: jsx_node_id,
                env: Box::new(env.clone()),
            };
            let b_label = format!("retbr{b_idx}_n{jsx_node_id}");
            let (bm, bp, bu) = self.compile_jsx_payload_unit(
                &b_label,
                &payload,
                &parent_ctx_hints,
                &[],
                span,
                &mut unit.read_paths_d0,
            )?;
            branch_unit_ids.push(Some(self.last_finalized_unit_id));
            branch_units.push((bm, bp, bu));
        }

        let region_slot = unit.alloc_num_slot();
        // Allocate region on `mount`
        {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let nums_loc = self.k.nums;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.push_i32(4);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, nums_loc, m_qb, region_slot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;
        }

        // Emit branch selector + `__pui_branchBegin` transition on both `mount` and `patch`!
        for is_patch in [false, true] {
            let choice_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            self.emit_multi_return_selector(
                unit,
                is_patch,
                mod_id,
                fn_id,
                preamble_end,
                &return_jsx_sites,
                env,
                choice_loc,
            )?;
            self.emit_branch_region_update(
                unit,
                is_patch,
                region_slot,
                choice_loc,
                false,
                &branch_units,
                env,
            )?;
        }

        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::MultiReturn,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: branch_unit_ids,
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn find_safe_preamble_end(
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

    fn emit_multi_return_selector(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start_op: usize,
        return_sites: &[(usize, usize, usize)],
        env: &mut ViewEnv,
        out_choice_local: u16,
    ) -> Result<(), String> {
        let ops_len = self.prog.modules[mod_id].tree.functions[fn_id].ops.len();
        let done_lbl = if is_patch {
            unit.patch.new_label()
        } else {
            unit.mount.new_label()
        };

        // Compute reachable stack depth `stack_h[idx]` relative to `start_op` (`0`) so:
        // 1. Any live stack operands (such as a `switch` discriminant at height 1) are cleanly `Drop`ped
        //    before jumping to `done_lbl` when replacing a `return <Branch/>;`, and
        // 2. Unreachable dead instructions emitted after `Return` (such as `switch` case fallthrough `Goto`s)
        //    are skipped cleanly!
        let mut stack_h: Vec<Option<i32>> = vec![None; ops_len + 1];
        if start_op <= ops_len {
            stack_h[start_op] = Some(0);
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            let mut idx = start_op;
            while idx < ops_len {
                let Some(h) = stack_h[idx] else {
                    idx += 1;
                    continue;
                };
                if let Some(&(_, jsx_op, _)) = return_sites.iter().find(|&&(s, _, _)| s == idx) {
                    idx = jsx_op + 2;
                    continue;
                }
                if idx + 1 < ops.len()
                    && matches!(
                        ops[idx].op,
                        IrOp::Bytecode(Instruction::Null | Instruction::Undefined)
                    )
                    && matches!(ops[idx + 1].op, IrOp::Bytecode(Instruction::Return))
                {
                    idx += 2;
                    continue;
                }
                match &ops[idx].op {
                    IrOp::UiMark(_)
                    | IrOp::EnterScope(_)
                    | IrOp::PrepareCatchScope(_)
                    | IrOp::LeaveScope(_)
                    | IrOp::ParameterInitializationEnd => {
                        stack_h[idx + 1] = Some(h);
                    }
                    IrOp::PushConstant(_) | IrOp::MakeClosure(_) | IrOp::UiJsx(_) => {
                        stack_h[idx + 1] = Some(h + 1);
                    }
                    IrOp::Bytecode(Instruction::Return) => {}
                    IrOp::Bytecode(insn) => {
                        if let Some((pops, pushes, jt)) = insn_stack_effect(insn) {
                            let nh = (h - pops).max(0) + pushes;
                            if let Some(t) = jt {
                                let tu = t as usize;
                                if tu >= start_op && tu <= ops_len {
                                    stack_h[tu] = Some(nh);
                                }
                                if !matches!(insn, Instruction::Goto(_)) {
                                    stack_h[idx + 1] = Some(nh);
                                }
                            } else {
                                stack_h[idx + 1] = Some(nh);
                            }
                        } else {
                            stack_h[idx + 1] = Some(h);
                        }
                    }
                    _ => {
                        stack_h[idx + 1] = Some(h);
                    }
                }
                idx += 1;
            }
        }

        // Map each reachable original IR op index -> label for jump targets in `[start_op..ops_len]`
        let mut op_labels = BTreeMap::new();
        {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            for idx in start_op..ops_len {
                if stack_h[idx].is_none() {
                    continue;
                }
                if let IrOp::Bytecode(
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
                ) = ops[idx].op
                {
                    let tu = t as usize;
                    if tu >= start_op && tu <= ops_len && !op_labels.contains_key(&tu) {
                        let lbl = if is_patch {
                            unit.patch.new_label()
                        } else {
                            unit.mount.new_label()
                        };
                        op_labels.insert(tu, lbl);
                    }
                }
            }
        }

        let mut i = start_op;
        while i < ops_len {
            if let Some(&lbl) = op_labels.get(&i) {
                if is_patch {
                    unit.patch.bind_label(lbl)?;
                } else {
                    unit.mount.bind_label(lbl)?;
                }
            }
            let Some(live_depth) = stack_h[i] else {
                i += 1;
                continue;
            };
            if let Some((b_idx, &(_, jsx_op, _))) = return_sites
                .iter()
                .enumerate()
                .find(|(_, (s, _, _))| *s == i)
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                for _ in 0..live_depth.max(0) {
                    b.emit(Instruction::Drop);
                }
                b.push_i32(b_idx as i32);
                b.emit(Instruction::PutLocal(out_choice_local));
                b.emit_jump(JumpOp::Goto, done_lbl);
                i = jsx_op + 2; // skip `[jsx_start..=jsx_op]; Return`
                continue;
            }
            let is_null_ret = {
                let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
                i + 1 < ops.len()
                    && matches!(
                        ops[i].op,
                        IrOp::Bytecode(Instruction::Null | Instruction::Undefined)
                    )
                    && matches!(ops[i + 1].op, IrOp::Bytecode(Instruction::Return))
            };
            if is_null_ret {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                for _ in 0..live_depth.max(0) {
                    b.emit(Instruction::Drop);
                }
                b.push_i32(-1);
                b.emit(Instruction::PutLocal(out_choice_local));
                b.emit_jump(JumpOp::Goto, done_lbl);
                i += 2;
                continue;
            }

            let step_limit = return_sites
                .iter()
                .filter_map(|&(s, _, _)| (s > i).then_some(s))
                .min()
                .unwrap_or(ops_len);

            if let Some(next_i) = self.try_emit_inline_borrow_array_op(
                unit, is_patch, mod_id, fn_id, i, step_limit, env,
            )? {
                i = next_i;
                continue;
            }
            if let Some(next_i) = self
                .try_emit_props_callback_call(unit, is_patch, mod_id, fn_id, i, step_limit, env)?
            {
                i = next_i;
                continue;
            }
            if let Some(next_i) = self.try_emit_special_field_read(
                unit, is_patch, mod_id, fn_id, i, step_limit, env, &op_labels,
            )? {
                i = next_i;
                continue;
            }

            self.emit_single_ir_op(unit, is_patch, mod_id, fn_id, i, env, &op_labels)?;
            i += 1;
        }

        if let Some(&lbl) = op_labels.get(&ops_len) {
            if is_patch {
                unit.patch.bind_label(lbl)?;
            } else {
                unit.mount.bind_label(lbl)?;
            }
        }
        if let Some(end_depth) = stack_h[ops_len] {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            for _ in 0..end_depth.max(0) {
                b.emit(Instruction::Drop);
            }
            b.push_i32(-1);
            b.emit(Instruction::PutLocal(out_choice_local));
        }
        let b = if is_patch {
            &mut unit.patch
        } else {
            &mut unit.mount
        };
        b.bind_label(done_lbl)?;
        Ok(())
    }

    // ========================================================================
    // JSX Element, Fragment, Control-Flow Region & Child Component Lowering
    // ========================================================================

    fn emit_jsx_node(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_id: usize,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let node = self.prog.modules[mod_id].tree.jsx_views[node_id].clone();

        // 1. Fragment `<>...</>`
        let Some(tag_name) = node.tag.clone() else {
            return self.emit_jsx_children_list(
                unit,
                mod_id,
                owner_fn,
                &node.children,
                env,
                parent,
                anchor,
            );
        };

        // Resolve tag symbol (`Intrinsic` or `Component`)
        let tag_sym = self.resolve_jsx_tag_symbol(mod_id, &tag_name);

        match tag_sym {
            Some(ResolvedSymbol::Intrinsic(ik)) if ik.host_node_type().is_some() => {
                let slot = self.emit_host_element(
                    unit, mod_id, owner_fn, node_id, &node, ik, env, parent, anchor,
                )?;
                Ok(vec![MountRoot::NodeSlot {
                    slot,
                    destroy_on_unmount: true,
                }])
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionShow)) => {
                self.emit_show_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionSwitch)) => {
                self.emit_switch_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionFor)) => {
                self.emit_for_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionIndex)) => {
                self.emit_index_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionPortal)) => {
                let overlay_roots = self.emit_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    ParentTarget::OverlayRoot,
                    AnchorTarget::Zero,
                )?;
                self.emit_link_sibling_anchors(unit, &overlay_roots, AnchorTarget::Zero)?;
                // Portal host nodes live in `overlay_root` (outside the enclosing parent subtree),
                // so marking `is_portal_root = true` ensures `ViewUnitPlan::derive_expected_cleanups`
                // tears down nested child regions/components first and always destroys portal roots last.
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
                self.emit_defer_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionErrorBoundary)) => {
                // Mount children directly in parent (preserving deterministic Protocol v1 checksums)
                self.emit_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    parent,
                    anchor,
                )
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionFocusRegion)) => {
                self.emit_focus_region(unit, mod_id, owner_fn, &node, env, parent, anchor)
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionVirtualList)) => {
                // Specialize `VirtualList` directly from `/__perceus_ui__/kit.tsx`!
                if let Some(kit_cid) = self.prog.components.iter().position(|c| {
                    c.local_name == "VirtualList"
                        && self.prog.modules[c.module_id]
                            .logical_path
                            .ends_with("/kit.tsx")
                }) {
                    return self.emit_child_component_call(
                        unit, mod_id, owner_fn, &node, kit_cid, env, parent, anchor,
                    );
                }
                Ok(Vec::new())
            }
            Some(ResolvedSymbol::Component(comp_id)) => self.emit_child_component_call(
                unit, mod_id, owner_fn, &node, comp_id, env, parent, anchor,
            ),
            _ => {
                // Unknown lowercase intrinsic fallback -> treat as `View`
                let slot = self.emit_host_element(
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

    fn resolve_jsx_tag_symbol(&self, mod_id: ModuleId, tag: &str) -> Option<ResolvedSymbol> {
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

    fn emit_jsx_children_list(
        &mut self,
        unit: &mut UnitBuilders,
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
                        self.emit_jsx_node(unit, mod_id, owner_fn, *cid, env, parent, anchor)?;
                    all_roots.append(&mut rs);
                }
                FrontEndJsxChild::Text { .. } => {
                    // Text children inside `<Text>` are handled directly by `emit_text_element_content`;
                    // stray whitespace text inside `<View>` is ignored by the JSX parser.
                }
                FrontEndJsxChild::Expr {
                    mark_expr_id: Some(eid),
                    span,
                    ..
                } => {
                    let mut rs = self.emit_jsx_expr_child(
                        unit, mod_id, owner_fn, *eid, *span, env, parent, anchor,
                    )?;
                    all_roots.append(&mut rs);
                }
                FrontEndJsxChild::Expr { .. } => {}
            }
        }
        Ok(all_roots)
    }

    /// Handle `{expr}` child inside a container (`{props.children}`, `{() => props.children(arg)}`,
    /// `{cond ? <A/> : <B/>}`, `{cond && <A/>}`)!
    fn emit_jsx_expr_child(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        mark_expr_id: u32,
        span: Span,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let Some(raw_range) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
            &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
            mark_expr_id,
        ) else {
            return Ok(Vec::new());
        };
        let range = self.trim_ir_range(mod_id, owner_fn, raw_range);
        if range.is_empty() {
            return Ok(Vec::new());
        }

        // 1. Check if `range` resolves to a specialized `BoundValue::SlotTemplate` (`{props.children}` / `{props.header}`)
        //    or a call `props.children(arg0, ...)` or arrow `() => props.children(arg0)`!
        if let Some(slot_res) = self.try_emit_slot_invocation(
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

        // 2. Check if `range` is a direct `IrOp::UiJsx(jid)`
        let single_jsx = {
            let ops = &self.prog.modules[mod_id].tree.functions[owner_fn].ops;
            ops.get(range.end - 1).and_then(|s| match s.op {
                IrOp::UiJsx(jid) if range.len() == 1 => Some(jid as usize),
                _ => None,
            })
        };
        if let Some(jid) = single_jsx {
            return self.emit_jsx_node(unit, mod_id, owner_fn, jid, env, parent, anchor);
        }

        // 3. Check for `{cond && <Elem/>}` (`<cond>; Dup; IfFalse(end); Drop; <jsx>`)
        if let Some((cond_range, then_jsx_id)) =
            self.match_logical_and_jsx(mod_id, owner_fn, range.clone())
        {
            // Check if `cond_range` folds statically in `env` (e.g. `props.label !== undefined`!)
            if let Some(const_b) =
                self.try_eval_static_bool(mod_id, owner_fn, cond_range.clone(), env)
            {
                if const_b {
                    return self.emit_jsx_node(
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
                env: Box::new(env.clone()),
            };
            return self.emit_inline_conditional_region(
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

        // 4. Check for single or chained ternary `{c0 ? <A/> : c1 ? <B/> : <C | null>}`
        if let Some((arms, else_opt)) =
            self.match_ternary_jsx_chain(mod_id, owner_fn, range.clone(), env)
        {
            if arms.len() == 1 {
                let (cond_range, then_opt) = arms.into_iter().next().unwrap();
                if let Some(const_b) =
                    self.try_eval_static_bool(mod_id, owner_fn, cond_range.clone(), env)
                {
                    let chosen = if const_b { then_opt } else { else_opt };
                    if let Some(pl) = chosen {
                        return self.emit_slot_payload_inline(unit, &pl, &[], parent, anchor);
                    }
                    return Ok(Vec::new());
                }
                return self.emit_inline_conditional_region(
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
            return self.emit_inline_multi_branch_region(
                unit, mod_id, owner_fn, arms, else_opt, false, span, env, parent, anchor,
            );
        }

        Ok(Vec::new())
    }

    fn emit_slot_payload_inline(
        &mut self,
        unit: &mut UnitBuilders,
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
                self.emit_jsx_node(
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
                self.emit_jsx_children_list(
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
                let mut sub_env = self.derive_child_closure_env(*mod_id, *arrow_fn_id, env);
                for (i, bv) in call_args.iter().enumerate() {
                    sub_env.args.insert(i as u16, bv.clone());
                }
                self.emit_function_jsx_body(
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

    fn try_emit_slot_invocation(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        range: Range<usize>,
        env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Option<Vec<MountRoot>>, String> {
        // Case 1: direct `{props.children}` / `{props.header}` / `{children}`
        if let Some(BoundValue::SlotTemplate(pl)) =
            self.resolve_bound_value_of_slice(mod_id, owner_fn, range.clone(), env)
        {
            let res = self.emit_slot_payload_inline(unit, &pl, &[], parent, anchor)?;
            return Ok(Some(res));
        }
        if matches!(
            self.resolve_bound_value_of_slice(mod_id, owner_fn, range.clone(), env),
            Some(BoundValue::ConstUndefined)
        ) {
            return Ok(Some(Vec::new()));
        }

        // Case 2: zero-arg thunk arrow `{() => props.children(entry.route)}` (e.g. `Stack` / `Tabs` in `nav.tsx`!)
        let thunk_arrow = {
            let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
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
            let mut sub_env = self.derive_child_closure_env(mod_id, cfid, env);
            // If the arrow returns a `props.children(...)` call rather than `UiJsx`, handle that too!
            let ret_slice = {
                let cfunc = &self.prog.modules[mod_id].tree.functions[cfid];
                let end = cfunc
                    .ops
                    .iter()
                    .position(|s| matches!(s.op, IrOp::Bytecode(Instruction::Return)))
                    .unwrap_or(cfunc.ops.len());
                0..end
            };
            let trimmed = self.trim_ir_range(mod_id, cfid, ret_slice);
            if let Some(res) = self.try_emit_slot_invocation(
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
                self.emit_function_jsx_body(unit, mod_id, cfid, &mut sub_env, parent, anchor)?;
            return Ok(Some(res));
        }

        // Case 3: render-prop call `props.children(arg0, arg1)` (`<props>; GetField2("children"); <args>; CallMethod(argc)`
        //         or `<children_local>; <args>; Call(argc)`)
        let call_parsed = {
            let func = &self.prog.modules[mod_id].tree.functions[owner_fn];
            let ops = &func.ops;
            if range.len() >= 3
                && let IrOp::Bytecode(Instruction::CallMethod(argc_u16)) = ops[range.end - 1].op
            {
                // Find `GetField2(prop_c)` after receiver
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
                if let Some(BoundValue::PropsObject(pmap)) =
                    self.resolve_bound_value_of_slice(mod_id, owner_fn, recv_range, env)
                {
                    pmap.get(&pname).cloned()
                } else {
                    None
                }
            } else {
                self.resolve_bound_value_of_slice(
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
                        .resolve_bound_value_of_slice(mod_id, owner_fn, ar.clone(), env)
                        .unwrap_or_else(|| BoundValue::CallerExpr {
                            mod_id,
                            fn_id: owner_fn,
                            range: ar,
                            env: Box::new(env.clone()),
                        });
                    call_bvs.push(bv);
                }
                let res = self.emit_slot_payload_inline(unit, &pl, &call_bvs, parent, anchor)?;
                return Ok(Some(res));
            }
        }

        Ok(None)
    }

    // ========================================================================
    // Built-in Host Elements (`View`, `Text`, `Image`, `TextInput`, `Scroll`, `Sprite`, `Surface`)
    // ========================================================================

    fn record_shadow_binding(
        &self,
        unit: &mut UnitBuilders,
        node_slot: usize,
        kind: PlannedBindingKind,
        expr_ops: Option<Range<usize>>,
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
            expr_ops,
            read_paths_d0: delta_reads,
            dirty_mask,
            num_slots: (before_nums..unit.num_slots).collect(),
            val_slots: (before_vals..unit.val_slots).collect(),
        });
    }

    fn emit_host_element(
        &mut self,
        unit: &mut UnitBuilders,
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

        // 1. Determine static vs dynamic `class` -> `style_id`
        let compiled_class = self.styles.node_classes.get(&(mod_id, node_id)).cloned();
        let static_style_id = match &compiled_class {
            Some(CompiledClassAttr::Static(sid)) => Some(*sid),
            None => Some(STYLE_ID_NONE),
            _ => None,
        };

        // Shadow `ViewPlan` node records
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

        // 2. Create host node in `mount`: `__pui_NODES[nb + node_slot] = __pui_create(host_type, parent, anchor, init_style)`
        {
            let cr_cv =
                unit.mount
                    .capture_parent_local(self.k.create, "__pui_create", false, false)?;
            let nid_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(cr_cv));
            unit.mount.push_i32(host_type);
            let m_nb = unit.m_nb;
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount
                .push_i32(static_style_id.unwrap_or(STYLE_ID_NONE));
            unit.mount.emit(Instruction::Call(4));
            unit.mount.emit(Instruction::PutLocal(nid_tmp));
            Self::emit_write_nodes_slot(
                &mut unit.mount,
                self.k.nodes,
                unit.m_nb,
                node_slot,
                |b2| {
                    b2.emit(Instruction::GetLocal(nid_tmp));
                    Ok(())
                },
            )?;

            if let Some(in_slot) = inner_node_slot {
                if kind == IntrinsicKind::ElemScroll {
                    let pr_cv =
                        unit.mount
                            .capture_parent_local(self.k.prop, "__pui_prop", false, false)?;
                    unit.mount.emit(Instruction::GetVarRef(pr_cv));
                    unit.mount.emit(Instruction::GetLocal(nid_tmp));
                    unit.mount.push_i32(30); // PROP_ID.overflow = 30
                    unit.mount.push_i32(1); // hidden
                    unit.mount.emit(Instruction::Call(3));
                    unit.mount.emit(Instruction::Drop);
                }
                let inner_type = if kind == IntrinsicKind::ElemTextInput {
                    1 // NODE_TEXT
                } else {
                    0 // NODE_VIEW
                };
                let in_tmp = unit
                    .mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?;
                unit.mount.emit(Instruction::GetVarRef(cr_cv));
                unit.mount.push_i32(inner_type);
                unit.mount.emit(Instruction::GetLocal(nid_tmp));
                unit.mount.push_i32(0);
                unit.mount.push_i32(STYLE_ID_NONE);
                unit.mount.emit(Instruction::Call(4));
                unit.mount.emit(Instruction::PutLocal(in_tmp));
                Self::emit_write_nodes_slot(
                    &mut unit.mount,
                    self.k.nodes,
                    unit.m_nb,
                    in_slot,
                    |b2| {
                        b2.emit(Instruction::GetLocal(in_tmp));
                        Ok(())
                    },
                )?;
            }
        }

        // 3. Dynamic `class` (`Cartesian` or `DynamicExpr`)
        if static_style_id.is_none()
            && let Some(c_attr) = compiled_class
        {
            let before_reads = unit.read_paths_d0.clone();
            let before_nums = unit.num_slots;
            let before_vals = unit.val_slots;
            let style_num_slot = unit.alloc_num_slot();
            self.emit_dynamic_class_update(unit, mod_id, node_slot, style_num_slot, &c_attr, env)?;
            self.record_shadow_binding(
                unit,
                node_slot,
                PlannedBindingKind::DynamicClass,
                None,
                &before_reads,
                before_nums,
                before_vals,
            );
        }

        // 4. Process attributes: `style={{ ... }}`, `debugName`, `focusable`, `hitRect`, `src`, `width`, `height`, `value`, `placeholder`, events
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
                    self.emit_style_object_attr(unit, mod_id, owner_fn, node_slot, value, env)?;
                    if unit.num_slots > before_nums
                        || unit.val_slots > before_vals
                        || unit.read_paths_d0.len() > before_reads.len()
                    {
                        self.record_shadow_binding(
                            unit,
                            node_slot,
                            PlannedBindingKind::StyleObject,
                            None,
                            &before_reads,
                            before_nums,
                            before_vals,
                        );
                    }
                }
                "debugName" => {
                    self.emit_debug_name_attr(unit, mod_id, owner_fn, node_slot, value, env)?;
                }
                "focusable" => {
                    focusable_attr = Some(value.clone());
                }
                "hitRect" => {
                    self.emit_hit_rect_attr(unit, mod_id, owner_fn, node_slot, value, env)?;
                }
                "src" if matches!(kind, IntrinsicKind::ElemImage | IntrinsicKind::ElemSprite) => {
                    let before_reads = unit.read_paths_d0.clone();
                    let before_nums = unit.num_slots;
                    let before_vals = unit.val_slots;
                    self.emit_image_src_attr(unit, mod_id, owner_fn, node_slot, value, env)?;
                    if unit.num_slots > before_nums
                        || unit.val_slots > before_vals
                        || unit.read_paths_d0.len() > before_reads.len()
                    {
                        self.record_shadow_binding(
                            unit,
                            node_slot,
                            PlannedBindingKind::ImageSrc,
                            None,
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
                    self.emit_numeric_prop_binding(
                        unit, mod_id, owner_fn, node_slot, 1, slot, value, env,
                    )?;
                    self.record_shadow_binding(
                        unit,
                        node_slot,
                        PlannedBindingKind::StyleProp(1),
                        None,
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
                    self.emit_numeric_prop_binding(
                        unit, mod_id, owner_fn, node_slot, 2, slot, value, env,
                    )?;
                    self.record_shadow_binding(
                        unit,
                        node_slot,
                        PlannedBindingKind::StyleProp(2),
                        None,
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
                    text_input_disabled =
                        self.attr_is_statically_truthy(mod_id, owner_fn, value, env);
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

        // Focusable registration (`TextInput` is focusable by default when not disabled)
        let force_focusable = kind == IntrinsicKind::ElemTextInput && !text_input_disabled;
        if force_focusable || focusable_attr.is_some() {
            self.emit_focusable_attr(
                unit,
                mod_id,
                owner_fn,
                node_slot,
                focusable_attr.as_ref(),
                force_focusable,
                env,
            )?;
        }

        // Event bindings
        if !event_attrs.is_empty() && !text_input_disabled {
            let before_cap_nums = unit.cap_num_slots;
            let before_cap_strs = unit.cap_str_slots;
            let before_groups = self.event_groups.len();
            self.emit_hoisted_node_events(unit, mod_id, owner_fn, node_slot, &event_attrs, env)?;
            if self.event_groups.len() > before_groups {
                let grp = &self.event_groups[self.event_groups.len() - 1];
                let ev_mask = event_attrs.iter().fold(0i32, |acc, (m, _)| acc | *m);
                unit.plan_handlers.push(PlannedHandler {
                    node_slot,
                    group_id: grp.group_id,
                    event_mask: ev_mask,
                    cap_num_slots: (before_cap_nums..unit.cap_num_slots).collect(),
                    cap_str_slots: (before_cap_strs..unit.cap_str_slots).collect(),
                });
            }
        }

        // 5. Element content / children
        match kind {
            IntrinsicKind::ElemText => {
                let before_reads = unit.read_paths_d0.clone();
                let before_nums = unit.num_slots;
                let before_vals = unit.val_slots;
                self.emit_text_element_content(
                    unit,
                    mod_id,
                    owner_fn,
                    node_slot,
                    &node.children,
                    env,
                )?;
                if unit.num_slots > before_nums
                    || unit.val_slots > before_vals
                    || unit.read_paths_d0.len() > before_reads.len()
                {
                    self.record_shadow_binding(
                        unit,
                        node_slot,
                        PlannedBindingKind::Text,
                        None,
                        &before_reads,
                        before_nums,
                        before_vals,
                    );
                }
            }
            IntrinsicKind::ElemTextInput => {
                let in_slot = inner_node_slot.expect("TextInput inner node");
                self.emit_text_input_wiring(
                    unit,
                    mod_id,
                    owner_fn,
                    node_slot,
                    in_slot,
                    text_input_value.as_ref(),
                    text_input_placeholder.as_ref(),
                    text_input_password,
                    text_input_disabled,
                    env,
                )?;
            }
            IntrinsicKind::ElemScroll => {
                let in_slot = inner_node_slot.expect("Scroll inner node");
                self.emit_scroll_wiring(
                    unit,
                    mod_id,
                    owner_fn,
                    node_slot,
                    in_slot,
                    scroll_dir_horiz,
                    scroll_content_h.as_ref(),
                    scroll_viewport_h.as_ref(),
                    scroll_init_off.as_ref(),
                    env,
                )?;
                let child_roots = self.emit_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    ParentTarget::NodeSlot(in_slot),
                    AnchorTarget::Zero,
                )?;
                self.emit_link_sibling_anchors(unit, &child_roots, AnchorTarget::Zero)?;
            }
            _ => {
                let child_roots = self.emit_jsx_children_list(
                    unit,
                    mod_id,
                    owner_fn,
                    &node.children,
                    env,
                    ParentTarget::NodeSlot(node_slot),
                    AnchorTarget::Zero,
                )?;
                self.emit_link_sibling_anchors(unit, &child_roots, AnchorTarget::Zero)?;
            }
        }

        Ok(node_slot)
    }

    fn attr_is_statically_truthy(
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

    // ========================================================================
    // `<Show>`, `<Switch>`, `<For>`, `<Index>`, `<__pui_FocusRegion>` Regions
    // ========================================================================

    fn emit_show_region(
        &mut self,
        unit: &mut UnitBuilders,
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
                        keep_alive = self.attr_is_statically_truthy(mod_id, owner_fn, value, env);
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
        let Some(when_range) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
            &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
            when_eid,
        ) else {
            return Ok(Vec::new());
        };
        let when_trimmed = self.trim_ir_range(mod_id, owner_fn, when_range);

        let then_payload =
            self.extract_children_slot_payload(mod_id, owner_fn, &node.children, env);
        let else_payload = fallback_attr
            .as_ref()
            .and_then(|fa| self.extract_attr_slot_payload(mod_id, owner_fn, fa, env));

        // If `then` is a 1-arg render-prop arrow `(val) => ...`, pass `(0, when_bv)` as `extra_bindings`
        // WITHOUT clobbering `aenv.args` (the enclosing function's parameter environment)!
        let then_extra_bindings = match &then_payload {
            Some(SlotPayload::RenderArrow {
                mod_id: am,
                arrow_fn_id: af,
                ..
            }) if !self.prog.modules[*am].tree.functions[*af]
                .parameters
                .is_empty() =>
            {
                let when_bv = self
                    .resolve_bound_value_of_slice(mod_id, owner_fn, when_trimmed.clone(), env)
                    .unwrap_or_else(|| BoundValue::CallerExpr {
                        mod_id,
                        fn_id: owner_fn,
                        range: when_trimmed.clone(),
                        env: Box::new(env.clone()),
                    });
                vec![(0u16, when_bv)]
            }
            _ => Vec::new(),
        };

        // Static fold when `when` is compile-time constant (e.g. `Tabs` `keepAlive`!)
        if let Some(const_b) =
            self.try_eval_static_bool(mod_id, owner_fn, when_trimmed.clone(), env)
        {
            if const_b {
                if let Some(pl) = then_payload {
                    let call_args: Vec<BoundValue> =
                        then_extra_bindings.into_iter().map(|(_, bv)| bv).collect();
                    return self.emit_slot_payload_inline(unit, &pl, &call_args, parent, anchor);
                }
            } else if let Some(pl) = else_payload {
                return self.emit_slot_payload_inline(unit, &pl, &[], parent, anchor);
            }
            return Ok(Vec::new());
        }

        self.emit_inline_conditional_region(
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

    fn emit_inline_conditional_region(
        &mut self,
        unit: &mut UnitBuilders,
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
        // Branch indices: `0 = else/fallback` (if present), `1 = then` (if present), `-1 = empty`
        let has_else = else_payload.is_some();
        let has_then = then_payload.is_some();
        if !has_else && !has_then {
            return Ok(Vec::new());
        }

        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let dummy_empty = (
            (String::new(), 0u16),
            (String::new(), 0u16),
            (String::new(), 0u16),
        );
        let (else_unit, else_uid) = if let Some(ep) = else_payload {
            let u = self.compile_jsx_payload_unit(
                "show_else",
                &ep,
                &parent_ctx_hints,
                &[],
                span,
                &mut unit.read_paths_d0,
            )?;
            (u, Some(self.last_finalized_unit_id))
        } else {
            (dummy_empty.clone(), None)
        };
        let (then_unit, then_uid) = if let Some(tp) = then_payload {
            let u = self.compile_jsx_payload_unit(
                "show_then",
                &tp,
                &parent_ctx_hints,
                &then_extra_bindings,
                span,
                &mut unit.read_paths_d0,
            )?;
            (u, Some(self.last_finalized_unit_id))
        } else {
            (dummy_empty, None)
        };
        let branch_units = vec![else_unit.clone(), then_unit.clone()];

        let region_slot = unit.alloc_num_slot();
        {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.push_i32(2);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, region_slot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;
        }

        for is_patch in [false, true] {
            let choice_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, cond_range.clone(), env)?;
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let false_lbl = b.new_label();
            let done_lbl = b.new_label();
            b.emit_jump(JumpOp::IfFalse, false_lbl);
            b.push_i32(if has_then { 1 } else { -1 });
            b.emit(Instruction::PutLocal(choice_loc));
            b.emit_jump(JumpOp::Goto, done_lbl);
            b.bind_label(false_lbl)?;
            b.push_i32(if has_else { 0 } else { -1 });
            b.emit(Instruction::PutLocal(choice_loc));
            b.bind_label(done_lbl)?;

            self.emit_branch_region_update(
                unit,
                is_patch,
                region_slot,
                choice_loc,
                keep_alive,
                &branch_units,
                env,
            )?;
        }

        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::InlineCond,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![else_uid, then_uid],
        });
        let _ = (has_else, has_then, &else_unit, &then_unit);
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn emit_inline_multi_branch_region(
        &mut self,
        unit: &mut UnitBuilders,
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
        let dummy_empty = (
            (String::new(), 0u16),
            (String::new(), 0u16),
            (String::new(), 0u16),
        );
        let mut branch_units = Vec::with_capacity(arms.len() + usize::from(else_payload.is_some()));
        let mut branch_unit_ids: Vec<Option<usize>> =
            Vec::with_capacity(arms.len() + usize::from(else_payload.is_some()));
        let mut arm_branch_ids = Vec::with_capacity(arms.len());
        for (idx, (_, pl_opt)) in arms.iter().enumerate() {
            if let Some(pl) = pl_opt {
                let u = self.compile_jsx_payload_unit(
                    &format!("tern_{idx}"),
                    pl,
                    &parent_ctx_hints,
                    &[],
                    span,
                    &mut unit.read_paths_d0,
                )?;
                arm_branch_ids.push(branch_units.len() as i32);
                branch_unit_ids.push(Some(self.last_finalized_unit_id));
                branch_units.push(u);
            } else {
                arm_branch_ids.push(-1);
                branch_unit_ids.push(None);
                branch_units.push(dummy_empty.clone());
            }
        }
        let fb_idx = if let Some(ep) = else_payload {
            let idx = branch_units.len() as i32;
            let u = self.compile_jsx_payload_unit(
                "tern_else",
                &ep,
                &parent_ctx_hints,
                &[],
                span,
                &mut unit.read_paths_d0,
            )?;
            branch_unit_ids.push(Some(self.last_finalized_unit_id));
            branch_units.push(u);
            idx
        } else {
            -1
        };

        let region_slot = unit.alloc_num_slot();
        {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.push_i32((branch_units.len().max(2)) as i32);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, region_slot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;
        }

        for is_patch in [false, true] {
            let choice_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            let done_lbl = if is_patch {
                unit.patch.new_label()
            } else {
                unit.mount.new_label()
            };
            for (idx, (cond_range, _)) in arms.iter().enumerate() {
                self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, cond_range.clone(), env)?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                let next_arm = b.new_label();
                b.emit_jump(JumpOp::IfFalse, next_arm);
                b.push_i32(arm_branch_ids[idx]);
                b.emit(Instruction::PutLocal(choice_loc));
                b.emit_jump(JumpOp::Goto, done_lbl);
                b.bind_label(next_arm)?;
            }
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.push_i32(fb_idx);
            b.emit(Instruction::PutLocal(choice_loc));
            b.bind_label(done_lbl)?;

            self.emit_branch_region_update(
                unit,
                is_patch,
                region_slot,
                choice_loc,
                keep_alive,
                &branch_units,
                env,
            )?;
        }

        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::InlineMultiBranch,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: branch_unit_ids,
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn emit_defer_region(
        &mut self,
        unit: &mut UnitBuilders,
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
            self.extract_children_slot_payload(mod_id, owner_fn, &node.children, env);
        let else_payload = fallback_attr
            .as_ref()
            .and_then(|fa| self.extract_attr_slot_payload(mod_id, owner_fn, fa, env));
        let has_else = else_payload.is_some();
        let has_then = then_payload.is_some();
        if !has_else && !has_then {
            return Ok(Vec::new());
        }

        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let dummy_empty = (
            (String::new(), 0u16),
            (String::new(), 0u16),
            (String::new(), 0u16),
        );
        let (else_unit, else_uid) = if let Some(ep) = else_payload {
            let u = self.compile_jsx_payload_unit(
                "defer_fb",
                &ep,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?;
            (u, Some(self.last_finalized_unit_id))
        } else {
            (dummy_empty.clone(), None)
        };
        let (then_unit, then_uid) = if let Some(tp) = then_payload {
            let u = self.compile_jsx_payload_unit(
                "defer_body",
                &tp,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?;
            (u, Some(self.last_finalized_unit_id))
        } else {
            (dummy_empty, None)
        };
        let branch_units = vec![else_unit.clone(), then_unit.clone()];

        let loc_slot = unit.alloc_loc_num_slot();
        let region_slot = unit.alloc_num_slot();

        // Mount: `__pui_deferInit(m_inst, loc_slot, frames ?? 1)` and mount `fallback` (branch 0 or -1)
        {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let di_cv = unit.mount.capture_parent_local(
                self.k.defer_init,
                "__pui_deferInit",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let m_inst = unit.m_inst;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.push_i32(2);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, region_slot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;

            let frames_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            if let Some(fv) = &frames_attr {
                self.emit_attr_value_expr(unit, false, mod_id, owner_fn, fv, env)?;
            } else {
                unit.mount.push_i32(1);
            }
            unit.mount.emit(Instruction::PutLocal(frames_tmp));
            unit.mount.emit(Instruction::GetVarRef(di_cv));
            unit.mount.emit(Instruction::GetLocal(m_inst));
            unit.mount.push_i32(loc_slot as i32);
            unit.mount.emit(Instruction::GetLocal(frames_tmp));
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::Drop);

            let m_choice = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.push_i32(if has_else { 0 } else { -1 });
            unit.mount.emit(Instruction::PutLocal(m_choice));
            self.emit_branch_region_update(
                unit,
                false,
                region_slot,
                m_choice,
                false,
                &branch_units,
                env,
            )?;
        }

        // Patch: check `__pui_LOC_NUMS[p_lnb + loc_slot] <= 0` -> branch 1 (`then`) vs branch 0 (`fallback`)
        {
            let p_choice = unit
                .patch
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            let ln_cv =
                unit.patch
                    .capture_parent_local(self.k.loc_nums, "__pui_LOC_NUMS", true, false)?;
            unit.patch.emit(Instruction::GetVarRef(ln_cv));
            unit.patch.emit(Instruction::GetLocal(unit.p_lnb));
            if loc_slot > 0 {
                unit.patch.push_i32(loc_slot as i32);
                unit.patch.emit(Instruction::Add);
            }
            unit.patch.emit(Instruction::GetArrayEl);
            unit.patch.push_i32(0);
            unit.patch.emit(Instruction::Lte);

            let false_lbl = unit.patch.new_label();
            let done_lbl = unit.patch.new_label();
            unit.patch.emit_jump(JumpOp::IfFalse, false_lbl);
            unit.patch.push_i32(if has_then { 1 } else { -1 });
            unit.patch.emit(Instruction::PutLocal(p_choice));
            unit.patch.emit_jump(JumpOp::Goto, done_lbl);
            unit.patch.bind_label(false_lbl)?;
            unit.patch.push_i32(if has_else { 0 } else { -1 });
            unit.patch.emit(Instruction::PutLocal(p_choice));
            unit.patch.bind_label(done_lbl)?;

            self.emit_branch_region_update(
                unit,
                true,
                region_slot,
                p_choice,
                false,
                &branch_units,
                env,
            )?;
        }

        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::Defer,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![else_uid, then_uid],
        });
        let _ = (has_else, has_then, &else_unit, &then_unit);
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn emit_switch_region(
        &mut self,
        unit: &mut UnitBuilders,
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
                    keep_alive = self.attr_is_statically_truthy(mod_id, owner_fn, value, env);
                }
            }
        }

        type MatchArmSpec = (Range<usize>, Option<SlotPayload>, Vec<(u16, BoundValue)>);
        let mut match_arms: Vec<MatchArmSpec> = Vec::new();
        for ch in &node.children {
            let FrontEndJsxChild::Element(mid) = ch else {
                continue;
            };
            let mnode = self.prog.modules[mod_id].tree.jsx_views[*mid].clone();
            let Some(mtag) = mnode.tag.as_deref() else {
                continue;
            };
            if self.resolve_jsx_tag_symbol(mod_id, mtag)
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
                        && self.attr_is_statically_truthy(mod_id, owner_fn, value, env)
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
            let Some(wr) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                weid,
            ) else {
                continue;
            };
            let w_trim = self.trim_ir_range(mod_id, owner_fn, wr);
            let mpl = self.extract_children_slot_payload(mod_id, owner_fn, &mnode.children, env);
            let extra = match &mpl {
                Some(SlotPayload::RenderArrow {
                    mod_id: am,
                    arrow_fn_id: af,
                    ..
                }) if !self.prog.modules[*am].tree.functions[*af]
                    .parameters
                    .is_empty() =>
                {
                    let wbv = self
                        .resolve_bound_value_of_slice(mod_id, owner_fn, w_trim.clone(), env)
                        .unwrap_or_else(|| BoundValue::CallerExpr {
                            mod_id,
                            fn_id: owner_fn,
                            range: w_trim.clone(),
                            env: Box::new(env.clone()),
                        });
                    vec![(0u16, wbv)]
                }
                _ => Vec::new(),
            };
            match_arms.push((w_trim, mpl, extra));
        }

        let fb_payload = fallback_attr
            .as_ref()
            .and_then(|fa| self.extract_attr_slot_payload(mod_id, owner_fn, fa, env));
        let has_fb = fb_payload.is_some();

        let parent_ctx_hints = unit.ctx_arg_hints.clone();
        let mut branch_units = Vec::with_capacity(match_arms.len() + usize::from(has_fb));
        let mut branch_unit_ids: Vec<Option<usize>> =
            Vec::with_capacity(match_arms.len() + usize::from(has_fb));
        for (idx, (_, pl_opt, extra)) in match_arms.iter().enumerate() {
            if let Some(pl) = pl_opt {
                let u = self.compile_jsx_payload_unit(
                    &format!("match_{idx}"),
                    pl,
                    &parent_ctx_hints,
                    extra,
                    node.span,
                    &mut unit.read_paths_d0,
                )?;
                branch_unit_ids.push(Some(self.last_finalized_unit_id));
                branch_units.push(u);
            } else {
                branch_unit_ids.push(None);
                branch_units.push(((String::new(), 0), (String::new(), 0), (String::new(), 0)));
            }
        }
        let fb_idx = if let Some(fbp) = fb_payload {
            let idx = branch_units.len() as i32;
            let u = self.compile_jsx_payload_unit(
                "switch_fb",
                &fbp,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?;
            branch_unit_ids.push(Some(self.last_finalized_unit_id));
            branch_units.push(u);
            idx
        } else {
            -1
        };

        let region_slot = unit.alloc_num_slot();
        {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.push_i32((branch_units.len().max(2)) as i32);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, region_slot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;
        }

        for is_patch in [false, true] {
            let choice_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            let done_lbl = if is_patch {
                unit.patch.new_label()
            } else {
                unit.mount.new_label()
            };
            for (idx, (w_range, _, _)) in match_arms.iter().enumerate() {
                self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, w_range.clone(), env)?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                let next_arm = b.new_label();
                b.emit_jump(JumpOp::IfFalse, next_arm);
                b.push_i32(idx as i32);
                b.emit(Instruction::PutLocal(choice_loc));
                b.emit_jump(JumpOp::Goto, done_lbl);
                b.bind_label(next_arm)?;
            }
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.push_i32(fb_idx);
            b.emit(Instruction::PutLocal(choice_loc));
            b.bind_label(done_lbl)?;

            self.emit_branch_region_update(
                unit,
                is_patch,
                region_slot,
                choice_loc,
                keep_alive,
                &branch_units,
                env,
            )?;
        }

        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::Switch,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: branch_unit_ids,
        });
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    /// Emit the zero-closure `__pui_branchBegin` state machine calling direct `CallBorrow` branch `mount`/`patch`/`unmount`s!
    #[allow(clippy::type_complexity)]
    fn emit_branch_region_update(
        &self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        region_slot: usize,
        choice_local: u16,
        keep_alive: bool,
        branch_units: &[((String, u16), (String, u16), (String, u16))],
        _env: &ViewEnv,
    ) -> Result<(), String> {
        let ctx_argc = unit.ctx_arg_count;
        let b = if is_patch {
            &mut unit.patch
        } else {
            &mut unit.mount
        };
        let qb_loc = if is_patch { unit.p_qb } else { unit.m_qb };

        let reg_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let act_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        Self::emit_read_nums_slot(b, self.k.nums, qb_loc, region_slot)?;
        b.push_i32(0);
        b.emit(Instruction::BitOr);
        b.emit(Instruction::PutLocal(reg_loc));

        let bb_cv =
            b.capture_parent_local(self.k.branch_begin, "__pui_branchBegin", false, false)?;
        b.emit(Instruction::GetVarRef(bb_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::GetLocal(choice_local));
        b.push_bool(keep_alive);
        b.emit(Instruction::Call(3));
        b.emit(Instruction::PutLocal(act_loc));

        let end_lbl = b.new_label();
        b.emit(Instruction::GetLocal(act_loc));
        b.push_i32(0);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfTrue, end_lbl);

        // Step 1: If `act === 3 || act === 4`, unmount pending previous branch!
        let after_unmount_lbl = b.new_label();
        b.emit(Instruction::GetLocal(act_loc));
        b.push_i32(3);
        b.emit(Instruction::Lt);
        b.emit_jump(JumpOp::IfTrue, after_unmount_lbl);
        b.emit(Instruction::GetLocal(act_loc));
        b.push_i32(5);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfTrue, after_unmount_lbl);

        let pb_cv = b.capture_parent_local(
            self.k.branch_pend_branch,
            "__pui_branchPendingUnmountBranch",
            false,
            false,
        )?;
        let pi_cv = b.capture_parent_local(
            self.k.branch_pend_inst,
            "__pui_branchPendingUnmountInst",
            false,
            false,
        )?;
        let prev_b_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let prev_i_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        b.emit(Instruction::GetVarRef(pb_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::Call(1));
        b.emit(Instruction::PutLocal(prev_b_loc));
        b.emit(Instruction::GetVarRef(pi_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::Call(1));
        b.emit(Instruction::PutLocal(prev_i_loc));

        for (b_idx, (_, _, (u_name, u_loc))) in branch_units.iter().enumerate() {
            if u_name.is_empty() {
                continue;
            }
            let skip_u = b.new_label();
            b.emit(Instruction::GetLocal(prev_b_loc));
            b.push_i32(b_idx as i32);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, skip_u);
            let u_cv = b.capture_parent_local(*u_loc, u_name, false, false)?;
            b.emit(Instruction::GetVarRef(u_cv));
            b.emit(Instruction::GetLocal(prev_i_loc));
            b.push_i32(1);
            b.emit(Instruction::Call(2));
            b.emit(Instruction::Drop);
            b.bind_label(skip_u)?;
        }
        b.bind_label(after_unmount_lbl)?;

        // Step 2: If `choice < 0`, done!
        b.emit(Instruction::GetLocal(choice_local));
        b.push_i32(0);
        b.emit(Instruction::Lt);
        b.emit_jump(JumpOp::IfTrue, end_lbl);

        // Step 3: If `act === 1 || act === 4`, patch active `choice`; else (`act === 2 || act === 3`), mount `choice`!
        let do_mount_lbl = b.new_label();
        b.emit(Instruction::GetLocal(act_loc));
        b.push_i32(2);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfTrue, do_mount_lbl);
        b.emit(Instruction::GetLocal(act_loc));
        b.push_i32(3);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfTrue, do_mount_lbl);

        // Patch active branch: `branchPatch(m, [ctx..], __pui_branchInst(reg, choice))`
        // If `keep_alive && act === 5` (re-attached branch after being detached), temporarily mark
        // all Domain-0 dirty words `-1` so every stale binding inside the re-attached subtree syncs!
        let bi_cv = b.capture_parent_local(self.k.branch_inst, "__pui_branchInst", false, false)?;
        let active_inst_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        b.emit(Instruction::GetVarRef(bi_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::GetLocal(choice_local));
        b.emit(Instruction::Call(2));
        b.emit(Instruction::PutLocal(active_inst_loc));

        let d0_words: Vec<(u16, String)> = if keep_alive {
            self.dirty_slots
                .domain_words
                .first()
                .map(|ws| {
                    ws.iter()
                        .enumerate()
                        .map(|(wi, &wloc)| (wloc, format!("__pui_d0_w{wi}")))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut saved_word_locs: Vec<(u16, u16)> = Vec::with_capacity(d0_words.len());
        let after_patch_lbl = b.new_label();
        if !d0_words.is_empty() {
            let skip_force = b.new_label();
            for (wloc, wname) in &d0_words {
                let wcv = b.capture_parent_local(*wloc, wname, false, false)?;
                let sloc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
                b.emit(Instruction::GetVarRef(wcv));
                b.emit(Instruction::PutLocal(sloc));
                saved_word_locs.push((wcv, sloc));
            }
            b.emit(Instruction::GetLocal(act_loc));
            b.push_i32(5);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, skip_force);
            for &(wcv, _) in &saved_word_locs {
                b.push_i32(-1);
                b.emit(Instruction::PutVarRef(wcv));
            }
            b.bind_label(skip_force)?;
        }

        for (b_idx, (_, (p_name, p_loc), _)) in branch_units.iter().enumerate() {
            if p_name.is_empty() {
                continue;
            }
            let skip_p = b.new_label();
            b.emit(Instruction::GetLocal(choice_local));
            b.push_i32(b_idx as i32);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, skip_p);
            let p_cv = b.capture_parent_local(*p_loc, p_name, false, false)?;
            b.emit(Instruction::GetVarRef(p_cv));
            b.emit(Instruction::GetArg(0));
            for c in 0..ctx_argc {
                b.emit(Instruction::GetArg(1 + c));
            }
            b.emit(Instruction::GetLocal(active_inst_loc));
            b.emit(Instruction::Call(2 + ctx_argc));
            b.emit(Instruction::Drop);
            b.emit_jump(JumpOp::Goto, after_patch_lbl);
            b.bind_label(skip_p)?;
        }
        b.bind_label(after_patch_lbl)?;
        if !saved_word_locs.is_empty() {
            let skip_restore = b.new_label();
            b.emit(Instruction::GetLocal(act_loc));
            b.push_i32(5);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, skip_restore);
            for &(wcv, sloc) in &saved_word_locs {
                b.emit(Instruction::GetLocal(sloc));
                b.emit(Instruction::PutVarRef(wcv));
            }
            b.bind_label(skip_restore)?;
        }
        b.emit_jump(JumpOp::Goto, end_lbl);

        // Mount fresh branch: `rootNode = branchMount(m, [ctx..], __pui_regionParent(reg), __pui_regionAnchor(reg))`
        b.bind_label(do_mount_lbl)?;
        let rp_cv =
            b.capture_parent_local(self.k.region_parent, "__pui_regionParent", false, false)?;
        let ra_cv =
            b.capture_parent_local(self.k.region_anchor, "__pui_regionAnchor", false, false)?;
        let brm_cv = b.capture_parent_local(
            self.k.branch_record_mount,
            "__pui_branchRecordMount",
            false,
            false,
        )?;
        let lmi_cv = b.capture_parent_local(
            self.last_mounted_inst_local,
            "__pui_last_mounted_inst",
            false,
            false,
        )?;
        let par_t = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let anc_t = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let rnode_t = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        b.emit(Instruction::GetVarRef(rp_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::Call(1));
        b.emit(Instruction::PutLocal(par_t));
        b.emit(Instruction::GetVarRef(ra_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::Call(1));
        b.emit(Instruction::PutLocal(anc_t));

        for (b_idx, ((m_name, m_loc), _, _)) in branch_units.iter().enumerate() {
            if m_name.is_empty() {
                continue;
            }
            let skip_m = b.new_label();
            b.emit(Instruction::GetLocal(choice_local));
            b.push_i32(b_idx as i32);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, skip_m);
            let m_cv = b.capture_parent_local(*m_loc, m_name, false, false)?;
            b.emit(Instruction::GetVarRef(m_cv));
            b.emit(Instruction::GetArg(0));
            for c in 0..ctx_argc {
                b.emit(Instruction::GetArg(1 + c));
            }
            b.emit(Instruction::GetLocal(par_t));
            b.emit(Instruction::GetLocal(anc_t));
            b.emit(Instruction::Call(3 + ctx_argc));
            b.emit(Instruction::PutLocal(rnode_t));

            b.emit(Instruction::GetVarRef(brm_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.push_i32(b_idx as i32);
            b.emit(Instruction::GetVarRef(lmi_cv));
            b.emit(Instruction::GetLocal(rnode_t));
            b.emit(Instruction::Call(4));
            b.emit(Instruction::Drop);
            b.emit_jump(JumpOp::Goto, end_lbl);
            b.bind_label(skip_m)?;
        }

        b.bind_label(end_lbl)?;
        Ok(())
    }
}

impl<'a> ViewCompiler<'a> {
    fn emit_for_region(
        &mut self,
        unit: &mut UnitBuilders,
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
        let Some(each_raw) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
            &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
            each_eid,
        ) else {
            return Ok(Vec::new());
        };
        let mut each_range = self.trim_ir_range(mod_id, owner_fn, each_raw);
        let mut select_where_fn: Option<(ModuleId, FunctionId)> = None;

        // Unwrap `select(source, { where: (it, idx) => ... })` when `sortBy`/`offset`/`limit` are absent!
        if let Some((inner_each, sel_where)) =
            self.try_unwrap_simple_select(mod_id, owner_fn, each_range.clone(), env)
        {
            each_range = inner_each;
            select_where_fn = sel_where;
        }

        // Inspect `each`: is it a linear `ModelPath` (`m.items` / `m.nav.entries`) or a shared/derived/const array (`D18`)?
        let each_bv = self.resolve_bound_value_of_slice(mod_id, owner_fn, each_range.clone(), env);
        let mut arr_regs_bundle_local = None;
        let mut linear_arr_chain: Option<Vec<String>> = None;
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
                if ty.as_ref().is_some_and(ModelType::is_linear_heap) {
                    let (_, rloc) = self
                        .dirty_slots
                        .ensure_array_path_regions(&chain, self.linker)?;
                    arr_regs_bundle_local = Some(rloc);
                }
                unit.read_paths_d0
                    .insert(ModelPath::ArrayStructure(chain.clone()));
                unit.read_paths_d0
                    .insert(ModelPath::ArrayElements(chain.clone()));
                linear_arr_chain = Some(chain);
            }
        }

        // Resolve `key={(it, idx) => it.id}` arrow: detect key field name & string vs numeric key!
        let (key_arrow, key_field_info, is_string_key) = self.analyze_for_key_attr(
            mod_id,
            owner_fn,
            key_attr.as_ref(),
            elem_ty_opt.as_ref(),
            env,
        );

        // Resolve `where={(it, idx) => cond}` arrow if present
        let where_arrow = where_attr
            .as_ref()
            .and_then(|wa| self.extract_inline_arrow(mod_id, owner_fn, wa))
            .or(select_where_fn);

        // Extract render-prop child `(item, idx) => <Row ... />`
        let Some(SlotPayload::RenderArrow {
            mod_id: row_mod_id,
            arrow_fn_id: row_fn_id,
            env: row_outer_env,
        }) = self.extract_children_slot_payload(mod_id, owner_fn, &node.children, env)
        else {
            return Ok(Vec::new());
        };
        let row_uses_pos_idx = self.prog.modules[row_mod_id].tree.functions[row_fn_id]
            .parameters
            .len()
            >= 2;

        // Allocate a `VALS` slot on `unit` when `each` is NOT a direct `BoundValue::ModelPath`
        // (e.g. `Shared<T[]>`, derived `const` array, `props.tabs` static array, or `IndexView`)!
        let non_model_source_val_slot = if !matches!(each_bv, Some(BoundValue::ModelPath { .. })) {
            Some(unit.alloc_val_slot())
        } else {
            None
        };

        // Compile the row `(mount, patch, unmount)` unit with 2 extra context args after parent's `ctx_arg_count`:
        // `origIdx` (at `1 + parent_ctx`) and `posIdx` (at `2 + parent_ctx`)!
        let parent_ctx = unit.ctx_arg_count;
        let orig_idx_arg = 1 + parent_ctx;
        let pos_idx_arg = 2 + parent_ctx;
        let mut row_ctx_hints = Vec::with_capacity((parent_ctx + 2) as usize);
        for c in 0..parent_ctx {
            row_ctx_hints.push((format!("c{c}"), TsTypeHint::Number));
        }
        if let Some(vs) = non_model_source_val_slot {
            // Pass the dynamic source array as a context arg `srcArr` (`orig_idx_arg` = `srcArr`, `orig_idx_arg+1` = `origIdx`, `orig_idx_arg+2` = `posIdx`)!
            let _ = vs;
        }
        row_ctx_hints.push(("origIdx".to_owned(), TsTypeHint::Number));
        row_ctx_hints.push(("posIdx".to_owned(), TsTypeHint::Number));

        // Build `item` `BoundValue` inside the row unit!
        let mut row_read_paths_d0 = BTreeSet::new();
        let (row_unit_triple, takes_src_arr_arg) = if let Some(BoundValue::ModelPath {
            steps,
            ..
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
            let u = self.compile_jsx_payload_unit(
                &format!("for_row_f{row_fn_id}"),
                &pl,
                &row_ctx_hints,
                &[(0, item_bv), (1, idx_bv)],
                node.span,
                &mut row_read_paths_d0,
            )?;
            (u, false)
        } else {
            // Shared / derived / const array source: pass `(srcArr, origIdx, posIdx)`!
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

            // Inside row unit (and any nested `<Show>` / `<Switch>` units that inherit `ext_hints`),
            // bind `arg 0` (`item`) directly to `srcArr[origIdx]` (`GetArg(src_arg)[GetArg(o_arg)]`)!
            let mut row_sub_env =
                self.derive_child_closure_env(row_mod_id, row_fn_id, &row_outer_env);
            let (mut r_unit, r_ph) =
                self.open_unit(&format!("for_shrow_f{row_fn_id}"), &ext_hints)?;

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
            let r_roots = self.emit_function_jsx_body(
                &mut r_unit,
                row_mod_id,
                row_fn_id,
                &mut row_sub_env,
                ParentTarget::UnitArg(rm_par),
                AnchorTarget::UnitArg(rm_anc),
            )?;
            self.emit_link_sibling_anchors(&mut r_unit, &r_roots, AnchorTarget::UnitArg(rm_anc))?;
            row_read_paths_d0.extend(r_unit.read_paths_d0.iter().cloned());
            let (rm, rp, ru) = self.finalize_unit(
                r_unit,
                r_ph,
                &r_roots,
                row_mod_id,
                node.span,
                None,
                &format!("for_shrow_f{row_fn_id}"),
                false,
            )?;
            ((rm, rp, ru), true)
        };
        let row_unit_id = self.last_finalized_unit_id;
        unit.read_paths_d0.extend(row_read_paths_d0.iter().cloned());

        // Optional `fallback` unit when list is empty (`len === 0`)
        let fb_unit_opt = if let Some(fa) = &fallback_attr
            && let Some(fb_pl) = self.extract_attr_slot_payload(mod_id, owner_fn, fa, env)
        {
            let fb_slot = unit.alloc_num_slot();
            let parent_ctx_hints = unit.ctx_arg_hints.clone();
            let u = self.compile_jsx_payload_unit(
                "for_fb",
                &fb_pl,
                &parent_ctx_hints,
                &[],
                node.span,
                &mut unit.read_paths_d0,
            )?;
            Some((fb_slot, u, self.last_finalized_unit_id))
        } else {
            None
        };

        let region_slot = unit.alloc_num_slot();
        // Allocate list region on `mount` + register in `arr_regs_bundle_local` if linear!
        {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.push_i32(16);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, region_slot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;

            if let Some(regs_loc) = arr_regs_bundle_local {
                let regs_cv =
                    unit.mount
                        .capture_parent_local(regs_loc, "__pui_arr_regs", false, false)?;
                unit.mount.emit(Instruction::GetVarRef(regs_cv));
                unit.mount.get_field2("push")?;
                unit.mount.emit(Instruction::GetLocal(reg_tmp));
                unit.mount.emit(Instruction::CallMethod(1));
                unit.mount.emit(Instruction::Drop);
            }
            if let Some((fb_slot, _, _)) = &fb_unit_opt {
                Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, *fb_slot, |b2| {
                    b2.push_i32(0);
                    Ok(())
                })?;
            }
        }

        // Emit staging + plan execution in BOTH `mount` and `patch`!
        let ((rm_name, rm_loc), (rp_name, rp_loc), (ru_name, ru_loc)) = row_unit_triple.clone();
        for is_patch in [false, true] {
            let reg_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            let plan_cnt_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            let src_arr_loc = if takes_src_arr_arg {
                let l = if is_patch {
                    unit.patch
                        .alloc_local(None, false, false, TsTypeHint::Shared)?
                } else {
                    unit.mount
                        .alloc_local(None, false, false, TsTypeHint::Shared)?
                };
                self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, each_range.clone(), env)?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::PutLocal(l));
                Some(l)
            } else {
                None
            };

            let qb_loc = if is_patch { unit.p_qb } else { unit.m_qb };
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                Self::emit_read_nums_slot(b, self.k.nums, qb_loc, region_slot)?;
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::PutLocal(reg_loc));
            }

            // On `patch` of an unfiltered linear array (`where_arrow.is_none()`), check if `ArrayStructure` is clean:
            // - If BOTH `ArrayStructure` and `ArrayElements` are clean (and no outer local dirty), skip `<For>` completely!
            // - If `ArrayStructure` is clean and ONLY `ArrayElements` is dirty, run O(1) `__pui_forBuildDirtyPlan`!
            let skip_for_lbl = if is_patch {
                Some(unit.patch.new_label())
            } else {
                None
            };
            let exec_plan_lbl = if is_patch {
                unit.patch.new_label()
            } else {
                unit.mount.new_label()
            };

            let mut for_patch_surviving_masks: Option<(DirtyMask, DirtyMask)> = None;
            if is_patch
                && self.dirty_bits_enabled
                && where_arrow.is_none()
                && let Some(ref chain) = linear_arr_chain
                && let Some(d0) = self.dirty.domains.first()
            {
                let struct_path = ModelPath::ArrayStructure(chain.clone());
                let elem_path = ModelPath::ArrayElements(chain.clone());
                let struct_mask = d0.read_mask_for([&struct_path]);
                let elem_mask = d0.read_mask_for([&elem_path]);
                let extra_row_paths: Vec<&ModelPath> = row_read_paths_d0
                    .iter()
                    .filter(|p| **p != struct_path && **p != elem_path)
                    .collect();
                let extra_row_mask = d0.read_mask_for(extra_row_paths);
                if key_field_info.is_some() && !row_uses_pos_idx {
                    for_patch_surviving_masks = Some((elem_mask.clone(), extra_row_mask.clone()));
                }

                let full_reconcile_lbl = unit.patch.new_label();
                let force_all_rows_lbl = unit.patch.new_label();
                let elem_only_lbl = unit.patch.new_label();

                // 1. Structural change (`push`/`pop`/`swap`/`removeAt`/`truncate`/`clear`): run keyed reconcile!
                self.emit_dirty_mask_jump_if_hit(
                    &mut unit.patch,
                    0,
                    &struct_mask,
                    full_reconcile_lbl,
                )?;

                // 2. Structure is unchanged, but local transient state or an outer model field read by rows
                //    (`r.id === m.selectedId`) changed: patch all existing rows in place WITHOUT staging keys or LIS!
                unit.patch.emit(Instruction::GetLocal(unit.p_loc_dirty));
                unit.patch.push_i32(0);
                unit.patch.emit(Instruction::StrictNeq);
                unit.patch.emit_jump(JumpOp::IfTrue, force_all_rows_lbl);
                self.emit_dirty_mask_jump_if_hit(
                    &mut unit.patch,
                    0,
                    &extra_row_mask,
                    force_all_rows_lbl,
                )?;

                // 3. Only `ArrayElements` changed: O(1) dirty-row plan!
                self.emit_dirty_mask_jump_if_hit(&mut unit.patch, 0, &elem_mask, elem_only_lbl)?;
                unit.patch
                    .emit_jump(JumpOp::Goto, skip_for_lbl.expect("is_patch"));

                let bdp_cv = unit.patch.capture_parent_local(
                    self.k.for_build_dirty_plan,
                    "__pui_forBuildDirtyPlan",
                    false,
                    false,
                )?;

                unit.patch.bind_label(force_all_rows_lbl)?;
                unit.patch.emit(Instruction::GetVarRef(bdp_cv));
                unit.patch.emit(Instruction::GetLocal(reg_loc));
                unit.patch.push_bool(true);
                unit.patch.push_bool(true);
                unit.patch.emit(Instruction::Call(3));
                unit.patch.emit(Instruction::PutLocal(plan_cnt_loc));
                unit.patch.emit_jump(JumpOp::Goto, exec_plan_lbl);

                // Element-only O(1) dirty-row plan!
                unit.patch.bind_label(elem_only_lbl)?;
                unit.patch.emit(Instruction::GetVarRef(bdp_cv));
                unit.patch.emit(Instruction::GetLocal(reg_loc));
                unit.patch.push_bool(true);
                unit.patch.push_bool(false);
                unit.patch.emit(Instruction::Call(3));
                unit.patch.emit(Instruction::PutLocal(plan_cnt_loc));
                unit.patch.emit_jump(JumpOp::Goto, exec_plan_lbl);

                unit.patch.bind_label(full_reconcile_lbl)?;
            }

            // Full keyed stage + LIS reconcile plan (`__pui_forStageBegin` -> direct array writes `0..len` -> `__pui_forBuildPlanNum|Str`)
            {
                let len_loc = if is_patch {
                    unit.patch
                        .alloc_local(None, false, false, TsTypeHint::Number)?
                } else {
                    unit.mount
                        .alloc_local(None, false, false, TsTypeHint::Number)?
                };
                let idx_loc = if is_patch {
                    unit.patch
                        .alloc_local(None, false, false, TsTypeHint::Number)?
                } else {
                    unit.mount
                        .alloc_local(None, false, false, TsTypeHint::Number)?
                };

                // Push `arr.length` (or `arr.count` if `IndexView`)
                if let Some(sal) = src_arr_loc {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    // Handle `IndexView` (`__indexView === true` -> unwrap `.source` & `.indices`) or ordinary array `.length`
                    let not_iv = b.new_label();
                    b.emit(Instruction::GetLocal(sal));
                    b.emit(Instruction::IsUndefinedOrNull);
                    let null_src = b.new_label();
                    let len_done = b.new_label();
                    b.emit_jump(JumpOp::IfTrue, null_src);
                    // Detect `IndexView` (`select(...)` returns `{ [INDEX_VIEW_SYMBOL]: true, source, indices, count }`):
                    // check `sal.indices !== undefined && typeof sal.count === "number"`!
                    b.emit(Instruction::GetLocal(sal));
                    b.get_field("indices")?;
                    b.emit(Instruction::IsUndefinedOrNull);
                    b.emit_jump(JumpOp::IfTrue, not_iv);
                    b.emit(Instruction::GetLocal(sal));
                    b.get_field("count")?;
                    b.emit(Instruction::TypeOf);
                    b.push_str("number")?;
                    b.emit(Instruction::StrictEq);
                    b.emit_jump(JumpOp::IfFalse, not_iv);
                    // Unwrap `IndexView` into a materialized array of matching elements so `srcArr[origIdx]` works uniformly!
                    let mat_loc = b.alloc_local(None, false, false, TsTypeHint::Shared)?;
                    let k_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
                    let cnt_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
                    b.emit(Instruction::ArrayFrom(0));
                    b.emit(Instruction::PutLocal(mat_loc));
                    b.push_i32(0);
                    b.emit(Instruction::PutLocal(k_loc));
                    b.emit(Instruction::GetLocal(sal));
                    b.get_field("count")?;
                    b.emit(Instruction::PutLocal(cnt_loc));
                    let iv_top = b.new_label();
                    let iv_end = b.new_label();
                    b.bind_label(iv_top)?;
                    b.emit(Instruction::GetLocal(k_loc));
                    b.emit(Instruction::GetLocal(cnt_loc));
                    b.emit(Instruction::Lt);
                    b.emit_jump(JumpOp::IfFalse, iv_end);
                    b.emit(Instruction::GetLocal(mat_loc));
                    b.get_field2("push")?;
                    b.emit(Instruction::GetLocal(sal));
                    b.get_field("source")?;
                    b.emit(Instruction::GetLocal(sal));
                    b.get_field("indices")?;
                    b.emit(Instruction::GetLocal(k_loc));
                    b.emit(Instruction::GetArrayEl);
                    b.emit(Instruction::GetArrayEl);
                    b.emit(Instruction::CallMethod(1));
                    b.emit(Instruction::Drop);
                    b.emit(Instruction::GetLocal(k_loc));
                    b.push_i32(1);
                    b.emit(Instruction::Add);
                    b.emit(Instruction::PutLocal(k_loc));
                    b.emit_jump(JumpOp::Goto, iv_top);
                    b.bind_label(iv_end)?;
                    b.emit(Instruction::GetLocal(mat_loc));
                    b.emit(Instruction::PutLocal(sal));
                    b.bind_label(not_iv)?;
                    b.emit(Instruction::GetLocal(sal));
                    b.get_field("length")?;
                    b.emit(Instruction::PutLocal(len_loc));
                    b.emit_jump(JumpOp::Goto, len_done);
                    b.bind_label(null_src)?;
                    b.push_i32(0);
                    b.emit(Instruction::PutLocal(len_loc));
                    b.bind_label(len_done)?;
                } else {
                    self.emit_expr_slice(
                        unit,
                        is_patch,
                        mod_id,
                        owner_fn,
                        each_range.clone(),
                        env,
                    )?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.get_field("length")?;
                    b.emit(Instruction::PutLocal(len_loc));
                }

                let has_where = where_arrow.is_some();
                let (stgk_loc, stgo_loc, stgc_loc, stg_top, stg_next, stg_end) = {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let fsb_cv = b.capture_parent_local(
                        self.k.for_stage_begin,
                        "__pui_forStageBegin",
                        false,
                        false,
                    )?;
                    let stgk_cv = if is_string_key {
                        b.capture_parent_local(self.k.stg_str, "__pui_STG_STR", true, false)?
                    } else {
                        b.capture_parent_local(self.k.stg_num, "__pui_STG_NUM", true, false)?
                    };
                    let sk = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                    b.emit(Instruction::GetVarRef(fsb_cv));
                    b.emit(Instruction::GetLocal(reg_loc));
                    b.emit(Instruction::GetLocal(len_loc));
                    b.emit(Instruction::Call(2));
                    b.emit(Instruction::Drop);
                    b.emit(Instruction::GetVarRef(stgk_cv));
                    b.emit(Instruction::PutLocal(sk));
                    let (so, sc) = if has_where {
                        let stgo_cv =
                            b.capture_parent_local(self.k.stg_orig, "__pui_STG_ORIG", true, false)?;
                        let so_l = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        let sc_l = b.alloc_local(None, false, false, TsTypeHint::Number)?;
                        b.emit(Instruction::GetVarRef(stgo_cv));
                        b.emit(Instruction::PutLocal(so_l));
                        b.push_i32(0);
                        b.emit(Instruction::PutLocal(sc_l));
                        (Some(so_l), sc_l)
                    } else {
                        (None, idx_loc)
                    };
                    b.push_i32(0);
                    b.emit(Instruction::PutLocal(idx_loc));
                    let t = b.new_label();
                    let n = b.new_label();
                    let e = b.new_label();
                    b.bind_label(t)?;
                    b.emit(Instruction::GetLocal(idx_loc));
                    b.emit(Instruction::GetLocal(len_loc));
                    b.emit(Instruction::Lt);
                    b.emit_jump(JumpOp::IfFalse, e);
                    (sk, so, sc, t, n, e)
                };

                // Build temporary `BoundValue` for `arr[idx_loc]` and `idx_loc` during staging!
                let iter_idx_bv = BoundValue::BuilderLocal {
                    mount_loc: if is_patch { 0 } else { idx_loc },
                    patch_loc: if is_patch { idx_loc } else { 0 },
                    is_string: false,
                };
                let iter_item_bv = if let Some(sal) = src_arr_loc {
                    let item_tmp = if is_patch {
                        unit.patch
                            .alloc_local(None, false, false, TsTypeHint::Shared)?
                    } else {
                        unit.mount
                            .alloc_local(None, false, false, TsTypeHint::Shared)?
                    };
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::GetLocal(sal));
                    b.emit(Instruction::GetLocal(idx_loc));
                    b.emit(Instruction::GetArrayEl);
                    b.emit(Instruction::PutLocal(item_tmp));
                    BoundValue::BuilderLocal {
                        mount_loc: if is_patch { 0 } else { item_tmp },
                        patch_loc: if is_patch { item_tmp } else { 0 },
                        is_string: false,
                    }
                } else {
                    // Evaluate `each[idx_loc]` via `CallerExpr` or `ModelPath`!
                    self.make_indexed_element_bound_value(
                        mod_id,
                        owner_fn,
                        each_range.clone(),
                        idx_loc,
                        is_patch,
                        elem_ty_opt.clone(),
                        env,
                    )?
                };

                // Optional `where(item, idx)` filter!
                if let Some((w_mod, w_fn)) = where_arrow {
                    self.emit_inline_arrow_expr(
                        unit,
                        is_patch,
                        w_mod,
                        w_fn,
                        &[iter_item_bv.clone(), iter_idx_bv.clone()],
                        env,
                    )?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit_jump(JumpOp::IfFalse, stg_next);
                }

                // Stage `(key, idx_loc)` directly into `stgk_loc` & `stgo_loc` via `PutArrayEl` (0 JS calls inside loop)!
                {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::GetLocal(stgk_loc));
                    b.emit(Instruction::GetLocal(stgc_loc));
                }
                if let Some((k_mod, k_fn)) = key_arrow {
                    self.emit_inline_arrow_expr(
                        unit,
                        is_patch,
                        k_mod,
                        k_fn,
                        &[iter_item_bv, iter_idx_bv],
                        env,
                    )?;
                } else {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::GetLocal(idx_loc));
                }
                {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    if is_string_key {
                        b.push_str("")?;
                        b.emit(Instruction::Add);
                    }
                    b.emit(Instruction::PutArrayEl);

                    if let Some(so_l) = stgo_loc {
                        b.emit(Instruction::GetLocal(so_l));
                        b.emit(Instruction::GetLocal(stgc_loc));
                        b.emit(Instruction::GetLocal(idx_loc));
                        b.emit(Instruction::PutArrayEl);

                        b.emit(Instruction::GetLocal(stgc_loc));
                        b.push_i32(1);
                        b.emit(Instruction::Add);
                        b.emit(Instruction::PutLocal(stgc_loc));
                    }

                    b.bind_label(stg_next)?;
                    b.emit(Instruction::GetLocal(idx_loc));
                    b.push_i32(1);
                    b.emit(Instruction::Add);
                    b.emit(Instruction::PutLocal(idx_loc));
                    b.emit_jump(JumpOp::Goto, stg_top);
                    b.bind_label(stg_end)?;

                    let fse_cv = b.capture_parent_local(
                        self.k.for_stage_end,
                        "__pui_forStageEnd",
                        false,
                        false,
                    )?;
                    b.emit(Instruction::GetVarRef(fse_cv));
                    b.emit(Instruction::GetLocal(reg_loc));
                    b.emit(Instruction::GetLocal(if has_where {
                        stgc_loc
                    } else {
                        len_loc
                    }));
                    b.emit(Instruction::Call(2));
                    b.emit(Instruction::Drop);

                    let bp_loc = if is_string_key {
                        self.k.for_build_plan_str
                    } else {
                        self.k.for_build_plan_num
                    };
                    let bp_name = if is_string_key {
                        "__pui_forBuildPlanStr"
                    } else {
                        "__pui_forBuildPlanNum"
                    };
                    if let Some((elem_m, extra_m)) = for_patch_surviving_masks {
                        // Compute `ps_loc = (p_loc_dirty != 0) || elem_mask_hit || extra_row_mask_hit`
                        // so structure-only ops (`swap`, `removeAt`, `push`, `truncate`) skip patching untouched surviving rows!
                        let mut combined_m = elem_m;
                        combined_m.union_with(&extra_m);
                        let ps_loc = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        let hit_lbl = b.new_label();
                        let ps_done = b.new_label();
                        b.emit(Instruction::GetLocal(unit.p_loc_dirty));
                        b.push_i32(0);
                        b.emit(Instruction::StrictNeq);
                        b.emit_jump(JumpOp::IfTrue, hit_lbl);
                        self.emit_dirty_mask_jump_if_hit(b, 0, &combined_m, hit_lbl)?;
                        b.push_bool(false);
                        b.emit(Instruction::PutLocal(ps_loc));
                        b.emit_jump(JumpOp::Goto, ps_done);
                        b.bind_label(hit_lbl)?;
                        b.push_bool(true);
                        b.emit(Instruction::PutLocal(ps_loc));
                        b.bind_label(ps_done)?;

                        let bp_cv = b.capture_parent_local(bp_loc, bp_name, false, false)?;
                        b.emit(Instruction::GetVarRef(bp_cv));
                        b.emit(Instruction::GetLocal(reg_loc));
                        b.emit(Instruction::GetLocal(ps_loc));
                        b.emit(Instruction::Call(2));
                        b.emit(Instruction::PutLocal(plan_cnt_loc));
                    } else {
                        let bp_cv = b.capture_parent_local(bp_loc, bp_name, false, false)?;
                        b.emit(Instruction::GetVarRef(bp_cv));
                        b.emit(Instruction::GetLocal(reg_loc));
                        b.emit(Instruction::Call(1));
                        b.emit(Instruction::PutLocal(plan_cnt_loc));
                    }
                }
            }

            // Execute plan steps `0 .. plan_cnt_loc`!
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.bind_label(exec_plan_lbl)?;
                self.emit_for_plan_executor_loop(
                    b,
                    reg_loc,
                    plan_cnt_loc,
                    parent_ctx,
                    src_arr_loc,
                    (&rm_name, rm_loc),
                    (&rp_name, rp_loc),
                    (&ru_name, ru_loc),
                )?;

                // Handle `<For fallback={...}>` when `__pui_regionCount(reg_loc) === 0`!
                if let Some((fb_slot, ((fbm_n, fbm_l), (fbp_n, fbp_l), (fbu_n, fbu_l)), _)) =
                    &fb_unit_opt
                {
                    let rc_cv = b.capture_parent_local(
                        self.k.region_count,
                        "__pui_regionCount",
                        false,
                        false,
                    )?;
                    let non_empty_lbl = b.new_label();
                    let fb_done_lbl = b.new_label();
                    let fb_inst_t = b.alloc_local(None, false, false, TsTypeHint::Number)?;
                    Self::emit_read_nums_slot(b, self.k.nums, qb_loc, *fb_slot)?;
                    b.push_i32(0);
                    b.emit(Instruction::BitOr);
                    b.emit(Instruction::PutLocal(fb_inst_t));

                    b.emit(Instruction::GetVarRef(rc_cv));
                    b.emit(Instruction::GetLocal(reg_loc));
                    b.emit(Instruction::Call(1));
                    b.push_i32(0);
                    b.emit(Instruction::Gt);
                    b.emit_jump(JumpOp::IfTrue, non_empty_lbl);

                    // Empty list: mount fallback if `fb_inst_t <= 0`, else patch fallback
                    let patch_fb_lbl = b.new_label();
                    b.emit(Instruction::GetLocal(fb_inst_t));
                    b.push_i32(0);
                    b.emit(Instruction::Gt);
                    b.emit_jump(JumpOp::IfTrue, patch_fb_lbl);

                    let rp_cv = b.capture_parent_local(
                        self.k.region_parent,
                        "__pui_regionParent",
                        false,
                        false,
                    )?;
                    let ra_cv = b.capture_parent_local(
                        self.k.region_anchor,
                        "__pui_regionAnchor",
                        false,
                        false,
                    )?;
                    let rsfn_cv = b.capture_parent_local(
                        self.k.region_set_fallback_node,
                        "__pui_regionSetFallbackNode",
                        false,
                        false,
                    )?;
                    let fbm_cv = b.capture_parent_local(*fbm_l, fbm_n, false, false)?;
                    let lmi_cv = b.capture_parent_local(
                        self.last_mounted_inst_local,
                        "__pui_last_mounted_inst",
                        false,
                        false,
                    )?;
                    b.emit(Instruction::GetVarRef(rsfn_cv));
                    b.emit(Instruction::GetLocal(reg_loc));
                    b.emit(Instruction::GetVarRef(fbm_cv));
                    b.emit(Instruction::GetArg(0));
                    for c in 0..parent_ctx {
                        b.emit(Instruction::GetArg(1 + c));
                    }
                    b.emit(Instruction::GetVarRef(rp_cv));
                    b.emit(Instruction::GetLocal(reg_loc));
                    b.emit(Instruction::Call(1));
                    b.emit(Instruction::GetVarRef(ra_cv));
                    b.emit(Instruction::GetLocal(reg_loc));
                    b.emit(Instruction::Call(1));
                    b.emit(Instruction::Call(3 + parent_ctx));
                    b.emit(Instruction::Call(2));
                    b.emit(Instruction::Drop);
                    Self::emit_write_nums_slot(b, self.k.nums, qb_loc, *fb_slot, |b2| {
                        b2.emit(Instruction::GetVarRef(lmi_cv));
                        Ok(())
                    })?;
                    b.emit_jump(JumpOp::Goto, fb_done_lbl);

                    b.bind_label(patch_fb_lbl)?;
                    let fbp_cv = b.capture_parent_local(*fbp_l, fbp_n, false, false)?;
                    b.emit(Instruction::GetVarRef(fbp_cv));
                    b.emit(Instruction::GetArg(0));
                    for c in 0..parent_ctx {
                        b.emit(Instruction::GetArg(1 + c));
                    }
                    b.emit(Instruction::GetLocal(fb_inst_t));
                    b.emit(Instruction::Call(2 + parent_ctx));
                    b.emit(Instruction::Drop);
                    b.emit_jump(JumpOp::Goto, fb_done_lbl);

                    b.bind_label(non_empty_lbl)?;
                    b.emit(Instruction::GetLocal(fb_inst_t));
                    b.push_i32(0);
                    b.emit(Instruction::Lte);
                    b.emit_jump(JumpOp::IfTrue, fb_done_lbl);
                    let fbu_cv = b.capture_parent_local(*fbu_l, fbu_n, false, false)?;
                    b.emit(Instruction::GetVarRef(fbu_cv));
                    b.emit(Instruction::GetLocal(fb_inst_t));
                    b.push_i32(1);
                    b.emit(Instruction::Call(2));
                    b.emit(Instruction::Drop);
                    b.emit(Instruction::GetVarRef(rsfn_cv));
                    b.emit(Instruction::GetLocal(reg_loc));
                    b.push_i32(0);
                    b.emit(Instruction::Call(2));
                    b.emit(Instruction::Drop);
                    Self::emit_write_nums_slot(b, self.k.nums, qb_loc, *fb_slot, |b2| {
                        b2.push_i32(0);
                        Ok(())
                    })?;

                    b.bind_label(fb_done_lbl)?;
                }

                if let Some(sk_lbl) = skip_for_lbl {
                    b.bind_label(sk_lbl)?;
                }
            }
        }

        if let Some((fb_slot, (_, _, _fbu), fb_uid)) = fb_unit_opt {
            unit.plan_child_units.push(PlannedChildUnit {
                inst_num_slot: fb_slot,
                root_node_slot: None,
                child_unit_id: fb_uid,
                always_destroy_host: true,
                parent: parent.to_planned(),
                anchor: anchor.to_planned(),
            });
        }
        if let Some(regs_loc) = arr_regs_bundle_local {
            self.list_region_arr_regs
                .insert((unit.unit_id, region_slot), regs_loc);
        }
        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::For,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![Some(row_unit_id)],
        });
        let _ = (&ru_name, ru_loc);
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn emit_for_plan_executor_loop(
        &self,
        b: &mut StackFnBuilder,
        reg_loc: u16,
        plan_cnt_loc: u16,
        parent_ctx: u16,
        src_arr_loc: Option<u16>,
        (rm_name, rm_loc): (&str, u16),
        (rp_name, rp_loc): (&str, u16),
        (ru_name, ru_loc): (&str, u16),
    ) -> Result<(), String> {
        let top = b.new_label();
        let next_step = b.new_label();
        let end = b.new_label();

        b.emit(Instruction::GetLocal(plan_cnt_loc));
        b.push_i32(0);
        b.emit(Instruction::Lte);
        b.emit_jump(JumpOp::IfTrue, end);

        let step_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let wbase_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let op_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let a_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let bb_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let c_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let rnode_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
        let pw_loc = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let rinsts_loc = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let rnodes_loc = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let rpar_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;

        let pw_cv = b.capture_parent_local(self.k.plan_words, "__pui_PLAN_WORDS", true, false)?;
        let rinsts_cv = b.capture_parent_local(self.k.reg_insts, "__pui_REG_INSTS", true, false)?;
        let rnodes_cv = b.capture_parent_local(self.k.reg_nodes, "__pui_REG_NODES", true, false)?;
        let rpar_var_cv =
            b.capture_parent_local(self.k.reg_parent, "__pui_REG_PARENT", true, false)?;
        let ca_cv = b.capture_parent_local(
            self.k.for_cursor_anchor,
            "__pui_forCursorAnchor",
            false,
            false,
        )?;
        let frmc_cv = b.capture_parent_local(
            self.k.for_record_mount_cursor,
            "__pui_forRecordMountCursor",
            false,
            false,
        )?;
        let fam_cv = b.capture_parent_local(
            self.k.for_apply_move_cursor,
            "__pui_forApplyMoveCursor",
            false,
            false,
        )?;
        let fak_cv = b.capture_parent_local(
            self.k.for_apply_keep_cursor,
            "__pui_forApplyKeepCursor",
            false,
            false,
        )?;
        let lmi_cv = b.capture_parent_local(
            self.last_mounted_inst_local,
            "__pui_last_mounted_inst",
            false,
            false,
        )?;
        let rm_cv = b.capture_parent_local(rm_loc, rm_name, false, false)?;
        let rp_cv = b.capture_parent_local(rp_loc, rp_name, false, false)?;
        let ru_cv = b.capture_parent_local(ru_loc, ru_name, false, false)?;

        b.emit(Instruction::GetVarRef(pw_cv));
        b.emit(Instruction::PutLocal(pw_loc));
        b.emit(Instruction::GetVarRef(rinsts_cv));
        b.emit(Instruction::PutLocal(rinsts_loc));
        b.emit(Instruction::GetVarRef(rnodes_cv));
        b.emit(Instruction::PutLocal(rnodes_loc));
        b.emit(Instruction::GetVarRef(rpar_var_cv));
        b.emit(Instruction::PutLocal(rpar_loc));

        b.push_i32(0);
        b.emit(Instruction::PutLocal(step_loc));
        b.bind_label(top)?;
        b.emit(Instruction::GetLocal(step_loc));
        b.emit(Instruction::GetLocal(plan_cnt_loc));
        b.emit(Instruction::Lt);
        b.emit_jump(JumpOp::IfFalse, end);

        b.emit(Instruction::GetLocal(step_loc));
        b.push_i32(2);
        b.emit(Instruction::Shl);
        b.emit(Instruction::PutLocal(wbase_loc));

        for (off, dst) in [(0, op_loc), (1, a_loc), (2, bb_loc), (3, c_loc)] {
            b.emit(Instruction::GetLocal(pw_loc));
            b.emit(Instruction::GetLocal(wbase_loc));
            if off > 0 {
                b.push_i32(off);
                b.emit(Instruction::Add);
            }
            b.emit(Instruction::GetArrayEl);
            b.emit(Instruction::PutLocal(dst));
        }

        let extra_src = u16::from(src_arr_loc.is_some());

        // Op 1: UNMOUNT(a=instId, b=rootNodeId)
        let not_1 = b.new_label();
        b.emit(Instruction::GetLocal(op_loc));
        b.push_i32(1);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfFalse, not_1);
        b.emit(Instruction::GetVarRef(ru_cv));
        b.emit(Instruction::GetLocal(a_loc));
        b.push_i32(1);
        b.emit(Instruction::Call(2));
        b.emit(Instruction::Drop);
        b.emit_jump(JumpOp::Goto, next_step);
        b.bind_label(not_1)?;

        // Op 2: MOUNT_ANCHOR(a=newPos, b=origIdx, c=anchorNode)
        let not_2 = b.new_label();
        b.emit(Instruction::GetLocal(op_loc));
        b.push_i32(2);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfFalse, not_2);
        b.emit(Instruction::GetVarRef(rm_cv));
        b.emit(Instruction::GetArg(0));
        for ctx_i in 0..parent_ctx {
            b.emit(Instruction::GetArg(1 + ctx_i));
        }
        if let Some(sal) = src_arr_loc {
            b.emit(Instruction::GetLocal(sal));
        }
        b.emit(Instruction::GetLocal(bb_loc)); // origIdx
        b.emit(Instruction::GetLocal(a_loc)); // posIdx = newPos
        b.emit(Instruction::GetLocal(rpar_loc));
        b.emit(Instruction::GetLocal(c_loc)); // anchorNode
        b.emit(Instruction::Call(5 + parent_ctx + extra_src));
        b.emit(Instruction::PutLocal(rnode_loc));
        b.emit(Instruction::GetLocal(rinsts_loc));
        b.emit(Instruction::GetLocal(a_loc));
        b.emit(Instruction::GetVarRef(lmi_cv));
        b.emit(Instruction::PutArrayEl);
        b.emit(Instruction::GetLocal(rnodes_loc));
        b.emit(Instruction::GetLocal(a_loc));
        b.emit(Instruction::GetLocal(rnode_loc));
        b.emit(Instruction::PutArrayEl);
        b.emit_jump(JumpOp::Goto, next_step);
        b.bind_label(not_2)?;

        // Op 3: MOUNT_CURSOR(a=newPos, b=origIdx)
        let not_3 = b.new_label();
        b.emit(Instruction::GetLocal(op_loc));
        b.push_i32(3);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfFalse, not_3);
        b.emit(Instruction::GetVarRef(rm_cv));
        b.emit(Instruction::GetArg(0));
        for ctx_i in 0..parent_ctx {
            b.emit(Instruction::GetArg(1 + ctx_i));
        }
        if let Some(sal) = src_arr_loc {
            b.emit(Instruction::GetLocal(sal));
        }
        b.emit(Instruction::GetLocal(bb_loc));
        b.emit(Instruction::GetLocal(a_loc));
        b.emit(Instruction::GetLocal(rpar_loc));
        b.emit(Instruction::GetVarRef(ca_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::Call(1));
        b.emit(Instruction::Call(5 + parent_ctx + extra_src));
        b.emit(Instruction::PutLocal(rnode_loc));
        b.emit(Instruction::GetVarRef(frmc_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::GetLocal(a_loc));
        b.emit(Instruction::GetVarRef(lmi_cv));
        b.emit(Instruction::GetLocal(rnode_loc));
        b.emit(Instruction::Call(4));
        b.emit(Instruction::Drop);
        b.emit_jump(JumpOp::Goto, next_step);
        b.bind_label(not_3)?;

        // Op 4: MOVE_CURSOR(a=newPos, b=instId, c=origIdx)
        let not_4 = b.new_label();
        let do_patch = b.new_label();
        b.emit(Instruction::GetLocal(op_loc));
        b.push_i32(4);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfFalse, not_4);
        b.emit(Instruction::GetVarRef(fam_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::GetLocal(a_loc));
        b.emit(Instruction::Call(2));
        b.emit(Instruction::Drop);
        b.emit_jump(JumpOp::Goto, do_patch);
        b.bind_label(not_4)?;

        // Op 5: KEEP_CURSOR(a=newPos, b=instId, c=origIdx)
        let not_5 = b.new_label();
        b.emit(Instruction::GetLocal(op_loc));
        b.push_i32(5);
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfFalse, not_5);
        b.emit(Instruction::GetVarRef(fak_cv));
        b.emit(Instruction::GetLocal(reg_loc));
        b.emit(Instruction::GetLocal(a_loc));
        b.emit(Instruction::Call(2));
        b.emit(Instruction::Drop);
        b.bind_label(not_5)?;

        // Op 4, 5, 6: PATCH(a=newPos, b=instId, c=origIdx)
        b.bind_label(do_patch)?;
        b.emit(Instruction::GetVarRef(rp_cv));
        b.emit(Instruction::GetArg(0));
        for ctx_i in 0..parent_ctx {
            b.emit(Instruction::GetArg(1 + ctx_i));
        }
        if let Some(sal) = src_arr_loc {
            b.emit(Instruction::GetLocal(sal));
        }
        b.emit(Instruction::GetLocal(c_loc)); // origIdx
        b.emit(Instruction::GetLocal(a_loc)); // posIdx = newPos
        b.emit(Instruction::GetLocal(bb_loc)); // instId
        b.emit(Instruction::Call(4 + parent_ctx + extra_src));
        b.emit(Instruction::Drop);

        b.bind_label(next_step)?;
        b.emit(Instruction::GetLocal(step_loc));
        b.push_i32(1);
        b.emit(Instruction::Add);
        b.emit(Instruction::PutLocal(step_loc));
        b.emit_jump(JumpOp::Goto, top);
        b.bind_label(end)?;
        Ok(())
    }

    fn emit_index_region(
        &mut self,
        unit: &mut UnitBuilders,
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
        let Some(each_raw) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
            &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
            each_eid,
        ) else {
            return Ok(Vec::new());
        };
        let each_range = self.trim_ir_range(mod_id, owner_fn, each_raw);
        let Some(SlotPayload::RenderArrow {
            mod_id: row_mod_id,
            arrow_fn_id: row_fn_id,
            env: row_outer_env,
        }) = self.extract_children_slot_payload(mod_id, owner_fn, &node.children, env)
        else {
            return Ok(Vec::new());
        };

        let is_count_mode = attr_name == "count";
        let each_bv = self.resolve_bound_value_of_slice(mod_id, owner_fn, each_range.clone(), env);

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
            // Buffer workspace or array expression `each[idx]`
            self.make_indexed_element_bound_value_from_unit_arg(
                mod_id,
                owner_fn,
                each_range.clone(),
                idx_arg,
                env,
            )?
        };

        let pl = SlotPayload::RenderArrow {
            mod_id: row_mod_id,
            arrow_fn_id: row_fn_id,
            env: row_outer_env,
        };
        let ((rm_name, rm_loc), (rp_name, rp_loc), (ru_name, ru_loc)) = self
            .compile_jsx_payload_unit(
                &format!("idx_row_f{row_fn_id}"),
                &pl,
                &row_ctx_hints,
                &[(0, item_bv), (1, idx_bv)],
                node.span,
                &mut unit.read_paths_d0,
            )?;
        let idx_row_uid = self.last_finalized_unit_id;

        let region_slot = unit.alloc_num_slot();
        {
            let ar_cv = unit.mount.capture_parent_local(
                self.k.alloc_region,
                "__pui_allocRegion",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let reg_tmp = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(ar_cv));
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.push_i32(16);
            unit.mount.emit(Instruction::Call(3));
            unit.mount.emit(Instruction::PutLocal(reg_tmp));
            Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, m_qb, region_slot, |b2| {
                b2.emit(Instruction::GetLocal(reg_tmp));
                Ok(())
            })?;
        }

        // Positional `<Index>` reconcile loop in `mount` and `patch`: ZERO closures!
        for is_patch in [false, true] {
            let new_len_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, each_range.clone(), env)?;
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let qb_loc = if is_patch { unit.p_qb } else { unit.m_qb };
            if !is_count_mode {
                b.get_field("length")?;
            }
            b.push_i32(0);
            b.emit(Instruction::BitOr);
            b.emit(Instruction::PutLocal(new_len_loc));

            let reg_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
            let old_len_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
            let i_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
            let rnode_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;

            Self::emit_read_nums_slot(b, self.k.nums, qb_loc, region_slot)?;
            b.push_i32(0);
            b.emit(Instruction::BitOr);
            b.emit(Instruction::PutLocal(reg_loc));

            let rc_cv =
                b.capture_parent_local(self.k.region_count, "__pui_regionCount", false, false)?;
            let ri_cv =
                b.capture_parent_local(self.k.region_inst, "__pui_regionInst", false, false)?;
            let rsc_cv = b.capture_parent_local(
                self.k.region_set_count,
                "__pui_regionSetCount",
                false,
                false,
            )?;
            let rss_cv = b.capture_parent_local(
                self.k.region_set_slot,
                "__pui_regionSetSlot",
                false,
                false,
            )?;
            let rpar_cv =
                b.capture_parent_local(self.k.region_parent, "__pui_regionParent", false, false)?;
            let ranc_cv =
                b.capture_parent_local(self.k.region_anchor, "__pui_regionAnchor", false, false)?;
            let lmi_cv = b.capture_parent_local(
                self.last_mounted_inst_local,
                "__pui_last_mounted_inst",
                false,
                false,
            )?;
            let rm_cv = b.capture_parent_local(rm_loc, &rm_name, false, false)?;
            let rp_cv = b.capture_parent_local(rp_loc, &rp_name, false, false)?;
            let ru_cv = b.capture_parent_local(ru_loc, &ru_name, false, false)?;

            b.emit(Instruction::GetVarRef(rc_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.emit(Instruction::Call(1));
            b.emit(Instruction::PutLocal(old_len_loc));

            // 1. Patch common `0 .. min(oldLen, newLen)`
            b.push_i32(0);
            b.emit(Instruction::PutLocal(i_loc));
            let p_top = b.new_label();
            let p_end = b.new_label();
            b.bind_label(p_top)?;
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetLocal(old_len_loc));
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfFalse, p_end);
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetLocal(new_len_loc));
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfFalse, p_end);

            b.emit(Instruction::GetVarRef(rp_cv));
            b.emit(Instruction::GetArg(0));
            for ctx_i in 0..parent_ctx {
                b.emit(Instruction::GetArg(1 + ctx_i));
            }
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetVarRef(ri_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::Call(2));
            b.emit(Instruction::Call(3 + parent_ctx));
            b.emit(Instruction::Drop);

            b.emit(Instruction::GetLocal(i_loc));
            b.push_i32(1);
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(i_loc));
            b.emit_jump(JumpOp::Goto, p_top);
            b.bind_label(p_end)?;

            // 2. Mount excess `oldLen .. newLen`
            b.emit(Instruction::GetLocal(old_len_loc));
            b.emit(Instruction::PutLocal(i_loc));
            let m_top = b.new_label();
            let m_end = b.new_label();
            b.bind_label(m_top)?;
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetLocal(new_len_loc));
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfFalse, m_end);

            b.emit(Instruction::GetVarRef(rm_cv));
            b.emit(Instruction::GetArg(0));
            for ctx_i in 0..parent_ctx {
                b.emit(Instruction::GetArg(1 + ctx_i));
            }
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetVarRef(rpar_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.emit(Instruction::Call(1));
            b.emit(Instruction::GetVarRef(ranc_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.emit(Instruction::Call(1));
            b.emit(Instruction::Call(4 + parent_ctx));
            b.emit(Instruction::PutLocal(rnode_loc));

            b.emit(Instruction::GetVarRef(rss_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetVarRef(lmi_cv));
            b.emit(Instruction::GetLocal(rnode_loc));
            b.emit(Instruction::Call(4));
            b.emit(Instruction::Drop);

            b.emit(Instruction::GetLocal(i_loc));
            b.push_i32(1);
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(i_loc));
            b.emit_jump(JumpOp::Goto, m_top);
            b.bind_label(m_end)?;

            // 3. Unmount excess `oldLen - 1` down to `newLen`
            b.emit(Instruction::GetLocal(old_len_loc));
            b.push_i32(1);
            b.emit(Instruction::Sub);
            b.emit(Instruction::PutLocal(i_loc));
            let u_top = b.new_label();
            let u_end = b.new_label();
            b.bind_label(u_top)?;
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetLocal(new_len_loc));
            b.emit(Instruction::Gte);
            b.emit_jump(JumpOp::IfFalse, u_end);

            b.emit(Instruction::GetVarRef(ru_cv));
            b.emit(Instruction::GetVarRef(ri_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::Call(2));
            b.push_i32(1);
            b.emit(Instruction::Call(2));
            b.emit(Instruction::Drop);

            b.emit(Instruction::GetLocal(i_loc));
            b.push_i32(1);
            b.emit(Instruction::Sub);
            b.emit(Instruction::PutLocal(i_loc));
            b.emit_jump(JumpOp::Goto, u_top);
            b.bind_label(u_end)?;

            b.emit(Instruction::GetVarRef(rsc_cv));
            b.emit(Instruction::GetLocal(reg_loc));
            b.emit(Instruction::GetLocal(new_len_loc));
            b.emit(Instruction::Call(2));
            b.emit(Instruction::Drop);
        }

        unit.plan_regions.push(PlannedRegion {
            kind: PlannedRegionKind::Index,
            region_num_slot: region_slot,
            parent: parent.to_planned(),
            anchor: anchor.to_planned(),
            child_unit_ids: vec![Some(idx_row_uid)],
        });
        let _ = (&ru_name, ru_loc);
        Ok(vec![MountRoot::RegionSlot(region_slot)])
    }

    fn emit_focus_region(
        &mut self,
        unit: &mut UnitBuilders,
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
                        trap = self.attr_is_statically_truthy(mod_id, owner_fn, value, env);
                    }
                    "gridCols" => {
                        if let Some(n) = self.try_eval_static_num(mod_id, owner_fn, value, env) {
                            grid_cols = (n as i32).max(1);
                        }
                    }
                    _ => {}
                }
            }
        }

        let scope_slot = unit.alloc_num_slot();
        if let Some(sa) = &scope_attr {
            self.emit_attr_value_expr(unit, false, mod_id, owner_fn, sa, env)?;
        } else {
            unit.mount.push_i32(0);
        }
        let sc_tmp = unit
            .mount
            .alloc_local(None, false, false, TsTypeHint::Number)?;
        unit.mount.push_i32(0);
        unit.mount.emit(Instruction::BitOr);
        unit.mount.emit(Instruction::PutLocal(sc_tmp));
        Self::emit_write_nums_slot(&mut unit.mount, self.k.nums, unit.m_qb, scope_slot, |b2| {
            b2.emit(Instruction::GetLocal(sc_tmp));
            Ok(())
        })?;
        if trap {
            let skip_push = unit.mount.new_label();
            unit.mount.emit(Instruction::GetLocal(sc_tmp));
            unit.mount.push_i32(0);
            unit.mount.emit(Instruction::Gt);
            unit.mount.emit_jump(JumpOp::IfFalse, skip_push);
            let push_cv = unit.mount.capture_parent_local(
                self.k.push_focus_scope,
                "__pui_pushFocusScope",
                false,
                false,
            )?;
            unit.mount.emit(Instruction::GetVarRef(push_cv));
            unit.mount.emit(Instruction::GetLocal(sc_tmp));
            unit.mount.emit(Instruction::Call(1));
            unit.mount.emit(Instruction::Drop);
            unit.mount.bind_label(skip_push)?;
            unit.plan_registrations
                .push(PlannedRegistration::FocusScope {
                    scope_num_slot: scope_slot,
                });
        } else {
            Self::emit_write_nums_slot(
                &mut unit.mount,
                self.k.nums,
                unit.m_qb,
                scope_slot,
                |b2| {
                    b2.push_i32(0);
                    Ok(())
                },
            )?;
        }

        let prev_scope = env.focus_scope_arg.clone();
        let prev_cols = env.focus_grid_cols;
        env.focus_scope_arg = Some(BoundValue::BuilderLocal {
            mount_loc: sc_tmp,
            patch_loc: 0,
            is_string: false,
        });
        env.focus_grid_cols = grid_cols;
        let res = self.emit_jsx_children_list(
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

    /// Specialize or invoke a child component `<Comp attr0={...} ...>{children}</Comp>` (`D15` — works identically
    /// for app child components AND `packages/perceus-ui/src/{nav.tsx,kit.tsx}` components!).
    fn emit_child_component_call(
        &mut self,
        unit: &mut UnitBuilders,
        caller_mod_id: ModuleId,
        caller_fn_id: FunctionId,
        node: &FrontEndJsxNode,
        comp_id: usize,
        caller_env: &mut ViewEnv,
        parent: ParentTarget,
        anchor: AnchorTarget,
    ) -> Result<Vec<MountRoot>, String> {
        let comp = self.prog.components[comp_id].clone();

        // Build `PropsObject` mapping each passed JSX attribute + `children` to `BoundValue`!
        let mut props_map: BTreeMap<String, BoundValue> = BTreeMap::new();
        for attr in &node.attributes {
            let FrontEndJsxAttr::Named { name, value, .. } = attr else {
                continue;
            };
            let bv = self.attr_value_to_bound_value(
                caller_mod_id,
                caller_fn_id,
                name,
                value,
                caller_env,
            );
            props_map.insert(name.clone(), bv);
        }
        if !node.children.is_empty()
            && let Some(ch_pl) = self.extract_children_slot_payload(
                caller_mod_id,
                caller_fn_id,
                &node.children,
                caller_env,
            )
        {
            props_map.insert("children".to_owned(), BoundValue::SlotTemplate(ch_pl));
        }

        // Check if `Comp` owns its own `local(...)` state (`ComponentSummary::local_fields`):
        // If `Comp` owns `local(...)` state AND has NO `SlotTemplate` / `CallbackArrow` props, compile as a
        // standalone sub-unit so its `instId` and `ComponentSlotReport` are isolated; otherwise specialize inline
        // directly into `unit` (zero `props` object, zero render-prop closures, zero `SubtreeEscape`s!).
        let mut child_env = ViewEnv {
            args: BTreeMap::new(),
            locals: BTreeMap::new(),
            closures: BTreeMap::new(),
            focus_scope_arg: caller_env.focus_scope_arg.clone(),
            focus_grid_cols: caller_env.focus_grid_cols,
        };
        // Handle both `function SubView(s: Focus<SubState>)` (direct model slice when single `m`/`model`/`slice` prop or 0-prop)
        // and standard JSX `function Comp(props: { ... })`!
        let takes_direct_focus = comp_takes_direct_focus_param(self.prog, &comp)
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

        // Specialize inline into `unit` (or sub-unit when isolated `local(...)` state is needed inside a conditional/list)!
        let comp_has_local = self
            .summaries
            .components
            .get(comp_id)
            .is_some_and(|cs| !cs.local_fields.is_empty());

        if !comp_has_local {
            return self.emit_function_jsx_body(
                unit,
                comp.module_id,
                comp.fn_id,
                &mut child_env,
                parent,
                anchor,
            );
        }

        // Component with its own `local(...)` state: compile into a dedicated sub-unit forwarding `unit.ctx_arg_count`!
        let parent_ctx = unit.ctx_arg_count;
        let mut ctx_hints = Vec::with_capacity(parent_ctx as usize);
        for c in 0..parent_ctx {
            ctx_hints.push((format!("c{c}"), TsTypeHint::Number));
        }
        let ((cm_name, cm_loc), (cp_name, cp_loc), (_cu_name, _cu_loc)) = self
            .compile_component_unit(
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
        let child_unit_id = self.last_finalized_unit_id;

        let child_inst_slot = unit.alloc_num_slot();
        let child_node_slot = unit.alloc_node_slot();

        // Mount child unit
        {
            let cm_cv = unit
                .mount
                .capture_parent_local(cm_loc, &cm_name, false, false)?;
            let lmi_cv = unit.mount.capture_parent_local(
                self.last_mounted_inst_local,
                "__pui_last_mounted_inst",
                false,
                false,
            )?;
            let m_nb = unit.m_nb;
            let m_qb = unit.m_qb;
            let rnode_t = unit
                .mount
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            unit.mount.emit(Instruction::GetVarRef(cm_cv));
            unit.mount.emit(Instruction::GetArg(0));
            for c in 0..parent_ctx {
                unit.mount.emit(Instruction::GetArg(1 + c));
            }
            self.emit_push_parent(&mut unit.mount, m_nb, parent)?;
            self.emit_push_anchor(&mut unit.mount, anchor);
            unit.mount.emit(Instruction::Call(3 + parent_ctx));
            unit.mount.emit(Instruction::PutLocal(rnode_t));

            Self::emit_write_nodes_slot(
                &mut unit.mount,
                self.k.nodes,
                m_nb,
                child_node_slot,
                |b2| {
                    b2.emit(Instruction::GetLocal(rnode_t));
                    Ok(())
                },
            )?;
            Self::emit_write_nums_slot(
                &mut unit.mount,
                self.k.nums,
                m_qb,
                child_inst_slot,
                |b2| {
                    b2.emit(Instruction::GetVarRef(lmi_cv));
                    Ok(())
                },
            )?;
        }

        // Patch child unit
        {
            let cp_cv = unit
                .patch
                .capture_parent_local(cp_loc, &cp_name, false, false)?;
            let p_qb = unit.p_qb;
            unit.patch.emit(Instruction::GetVarRef(cp_cv));
            unit.patch.emit(Instruction::GetArg(0));
            for c in 0..parent_ctx {
                unit.patch.emit(Instruction::GetArg(1 + c));
            }
            Self::emit_read_nums_slot(&mut unit.patch, self.k.nums, p_qb, child_inst_slot)?;
            unit.patch.push_i32(0);
            unit.patch.emit(Instruction::BitOr);
            unit.patch.emit(Instruction::Call(2 + parent_ctx));
            unit.patch.emit(Instruction::Drop);
        }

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
}

fn comp_takes_direct_focus_param(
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

fn find_jsx_subtree_start_op(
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

fn collect_jsx_subtree_expr_ids(node_id: usize, all_nodes: &[FrontEndJsxNode], out: &mut Vec<u32>) {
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

// ============================================================================
// Element Attribute / Text / Style / Preamble / Expression / Handler / Sub Lowering
// ============================================================================

impl<'a> ViewCompiler<'a> {
    fn trim_ir_range(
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
                    | IrOp::Bytecode(Instruction::SetLocalUninitialized(_))
            )
        {
            range.end -= 1;
        }
        range
    }

    fn extract_children_slot_payload(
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
                        env: Box::new(env.clone()),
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
                                env: Box::new(env.clone()),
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
            env: Box::new(env.clone()),
        })
    }

    fn extract_attr_slot_payload(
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
                env: Box::new(env.clone()),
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
                                env: Box::new(env.clone()),
                            });
                        }
                        IrOp::MakeClosure(c_idx) => {
                            if let Some(IrConstant::Child(cfid)) =
                                func.constants.get(c_idx as usize)
                            {
                                return Some(SlotPayload::RenderArrow {
                                    mod_id,
                                    arrow_fn_id: *cfid,
                                    env: Box::new(env.clone()),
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
                        env: Box::new(env.clone()),
                    });
                }
                None
            }
            _ => None,
        }
    }

    fn extract_inline_arrow(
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
    fn analyze_for_key_attr(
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
    fn try_unwrap_simple_select(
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

    fn match_logical_and_jsx(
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
    fn match_ternary_jsx_chain(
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

    fn slice_to_jsx_branch_payload(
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
                env: Box::new(env.clone()),
            }));
        }
        None
    }

    fn attr_value_to_bound_value(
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
                env: Box::new(env.clone()),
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
                        env: Box::new(env.clone()),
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
                            env: Box::new(env.clone()),
                        };
                    }
                    return BoundValue::SlotTemplate(SlotPayload::RenderArrow {
                        mod_id,
                        arrow_fn_id: *cfid,
                        env: Box::new(env.clone()),
                    });
                }
                BoundValue::CallerExpr {
                    mod_id,
                    fn_id: owner_fn,
                    range: r,
                    env: Box::new(env.clone()),
                }
            }
            FrontEndJsxAttrValue::Expr { .. } => BoundValue::ConstUndefined,
        }
    }

    fn resolve_bound_value_of_slice(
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

    fn make_indexed_element_bound_value(
        &mut self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        arr_range: Range<usize>,
        idx_builder_local: u16,
        is_patch: bool,
        _elem_ty: Option<ModelType>,
        env: &ViewEnv,
    ) -> Result<BoundValue, String> {
        self.build_array_elem_local_read_bv(
            mod_id,
            owner_fn,
            arr_range,
            idx_builder_local,
            is_patch,
            env,
        )
    }

    fn make_indexed_element_bound_value_from_unit_arg(
        &mut self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        arr_range: Range<usize>,
        idx_unit_arg: u16,
        env: &ViewEnv,
    ) -> Result<BoundValue, String> {
        let (syn_loc, syn_range) = {
            let tree = &mut self.prog.modules[mod_id].tree;
            let tmp_nid = tree.names.intern("__pui_tmp");
            let func = &mut tree.functions[owner_fn];
            let l = u16::try_from(func.locals.len()).map_err(|_| "IR local overflow".to_owned())?;
            func.locals.push(tmp_nid);
            let start = func.ops.len();
            for p in arr_range {
                let op_copy =
                    crate::engine::compiler::ui::emitter::clone_spanned_ir_op(&func.ops[p]);
                func.ops.push(op_copy);
            }
            func.ops
                .push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(l)),
                    pc_site: None,
                });
            func.ops
                .push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArrayEl),
                    pc_site: None,
                });
            let end = func.ops.len();
            (l, start..end)
        };
        let mut nenv = env.clone();
        nenv.locals.insert(
            syn_loc,
            BoundValue::UnitArg {
                arg_idx: idx_unit_arg,
                is_string: false,
            },
        );
        Ok(BoundValue::CallerExpr {
            mod_id,
            fn_id: owner_fn,
            range: syn_range,
            env: Box::new(nenv),
        })
    }

    fn try_eval_static_number_range(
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

    fn try_eval_static_bool(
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

    fn try_eval_static_num(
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

    // ========================================================================
    // Host Element Prop / Text / Style / Focus / Event Emitters
    // ========================================================================

    fn emit_dynamic_class_update(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        node_slot: usize,
        style_num_slot: usize,
        c_attr: &CompiledClassAttr,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            let sid_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            match c_attr {
                CompiledClassAttr::Static(sid) => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.push_i32(*sid);
                    b.emit(Instruction::PutLocal(sid_loc));
                }
                CompiledClassAttr::Cartesian {
                    owner_fn,
                    inputs,
                    combo_style_ids,
                } => {
                    let combo_loc = if is_patch {
                        unit.patch
                            .alloc_local(None, false, false, TsTypeHint::Number)?
                    } else {
                        unit.mount
                            .alloc_local(None, false, false, TsTypeHint::Number)?
                    };
                    {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.push_i32(0);
                        b.emit(Instruction::PutLocal(combo_loc));
                    }
                    for inp in inputs {
                        let radix = inp.radix() as i32;
                        let choice_t = if is_patch {
                            unit.patch
                                .alloc_local(None, false, false, TsTypeHint::Number)?
                        } else {
                            unit.mount
                                .alloc_local(None, false, false, TsTypeHint::Number)?
                        };
                        match inp {
                            CondClassInput::Bool {
                                cond_range,
                                true_choice,
                                false_choice,
                            } => {
                                self.emit_expr_slice(
                                    unit,
                                    is_patch,
                                    mod_id,
                                    *owner_fn,
                                    cond_range.clone(),
                                    env,
                                )?;
                                let b = if is_patch {
                                    &mut unit.patch
                                } else {
                                    &mut unit.mount
                                };
                                let f_lbl = b.new_label();
                                let d_lbl = b.new_label();
                                b.emit_jump(JumpOp::IfFalse, f_lbl);
                                b.push_i32(*true_choice as i32);
                                b.emit(Instruction::PutLocal(choice_t));
                                b.emit_jump(JumpOp::Goto, d_lbl);
                                b.bind_label(f_lbl)?;
                                b.push_i32(*false_choice as i32);
                                b.emit(Instruction::PutLocal(choice_t));
                                b.bind_label(d_lbl)?;
                            }
                            CondClassInput::MultiBranch {
                                cond_ranges,
                                choice_count,
                            } => {
                                let d_lbl = if is_patch {
                                    unit.patch.new_label()
                                } else {
                                    unit.mount.new_label()
                                };
                                for (arm_i, cr) in cond_ranges.iter().enumerate() {
                                    self.emit_expr_slice(
                                        unit,
                                        is_patch,
                                        mod_id,
                                        *owner_fn,
                                        cr.clone(),
                                        env,
                                    )?;
                                    let b = if is_patch {
                                        &mut unit.patch
                                    } else {
                                        &mut unit.mount
                                    };
                                    let nxt = b.new_label();
                                    b.emit_jump(JumpOp::IfFalse, nxt);
                                    b.push_i32(arm_i as i32);
                                    b.emit(Instruction::PutLocal(choice_t));
                                    b.emit_jump(JumpOp::Goto, d_lbl);
                                    b.bind_label(nxt)?;
                                }
                                let b = if is_patch {
                                    &mut unit.patch
                                } else {
                                    &mut unit.mount
                                };
                                b.push_i32((choice_count.saturating_sub(1)) as i32);
                                b.emit(Instruction::PutLocal(choice_t));
                                b.bind_label(d_lbl)?;
                            }
                        }
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::GetLocal(combo_loc));
                        b.push_i32(radix);
                        b.emit(Instruction::Mul);
                        b.emit(Instruction::GetLocal(choice_t));
                        b.emit(Instruction::Add);
                        b.emit(Instruction::PutLocal(combo_loc));
                    }

                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let mapped_done = b.new_label();
                    for (ci, &csid) in combo_style_ids.iter().enumerate() {
                        let nxt = b.new_label();
                        b.emit(Instruction::GetLocal(combo_loc));
                        b.push_i32(ci as i32);
                        b.emit(Instruction::StrictEq);
                        b.emit_jump(JumpOp::IfFalse, nxt);
                        b.push_i32(csid);
                        b.emit(Instruction::PutLocal(sid_loc));
                        b.emit_jump(JumpOp::Goto, mapped_done);
                        b.bind_label(nxt)?;
                    }
                    b.push_i32(STYLE_ID_NONE);
                    b.emit(Instruction::PutLocal(sid_loc));
                    b.bind_label(mapped_done)?;
                }
                CompiledClassAttr::DynamicExpr {
                    owner_fn,
                    expr_range,
                } => {
                    self.emit_expr_slice(
                        unit,
                        is_patch,
                        mod_id,
                        *owner_fn,
                        expr_range.clone(),
                        env,
                    )?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let cls_t = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                    b.emit(Instruction::PutLocal(cls_t));
                    let sid_cv =
                        b.capture_parent_local(self.k.style_id, "__pui_styleId", false, false)?;
                    b.emit(Instruction::GetVarRef(sid_cv));
                    b.emit(Instruction::GetLocal(cls_t));
                    b.emit(Instruction::Call(1));
                    b.emit(Instruction::PutLocal(sid_loc));
                }
            }

            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
            let qb_loc = if is_patch { unit.p_qb } else { unit.m_qb };
            if is_patch {
                if self.direct_host.is_some() {
                    Self::emit_bump_cost(b, self.k.cost, 1, 1)?;
                } else {
                    let rbe_cv = b.capture_parent_local(
                        self.k.record_binding_eval,
                        "__pui_recordBindingEval",
                        false,
                        false,
                    )?;
                    b.emit(Instruction::GetVarRef(rbe_cv));
                    b.push_i32(1);
                    b.emit(Instruction::Call(1));
                    b.emit(Instruction::Drop);
                }
            }
            let same_lbl = b.new_label();
            if is_patch {
                Self::emit_read_nums_slot(b, self.k.nums, qb_loc, style_num_slot)?;
                b.emit(Instruction::GetLocal(sid_loc));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, same_lbl);
            }

            Self::emit_write_nums_slot(b, self.k.nums, qb_loc, style_num_slot, |b2| {
                b2.emit(Instruction::GetLocal(sid_loc));
                Ok(())
            })?;
            // Skip `setStyle(-1)` on first mount when node was already created with `STYLE_NONE`
            if !is_patch {
                b.emit(Instruction::GetLocal(sid_loc));
                b.push_i32(0);
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfTrue, same_lbl);
            }
            if let Some(dh) = self.direct_host {
                Self::emit_bump_cost(b, self.k.cost, 2, 1)?;
                let st_cv = b.capture_parent_local(dh.style, "__pui_h_style", false, false)?;
                b.emit(Instruction::GetVarRef(st_cv));
                Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
                b.emit(Instruction::GetLocal(sid_loc));
                b.emit(Instruction::Call(2));
                b.emit(Instruction::Drop);
            } else {
                let st_cv = b.capture_parent_local(self.k.style, "__pui_style", false, false)?;
                b.emit(Instruction::GetVarRef(st_cv));
                Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
                b.emit(Instruction::GetLocal(sid_loc));
                b.emit(Instruction::Call(2));
                b.emit(Instruction::Drop);
            }
            b.bind_label(same_lbl)?;
        }
        Ok(())
    }

    fn emit_style_object_attr(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        val: &FrontEndJsxAttrValue,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let FrontEndJsxAttrValue::Expr {
            mark_expr_id: Some(eid),
            ..
        } = val
        else {
            return Ok(());
        };
        let Some(raw) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
            &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
            *eid,
        ) else {
            return Ok(());
        };
        let mut r = self.trim_ir_range(mod_id, owner_fn, raw);
        let mut eff_mod = mod_id;
        let mut eff_fn = owner_fn;
        let mut eff_env = env.clone();

        // Follow `style={props.style}` / destructured `style={style}` specialization (including multi-hop forwarding)!
        for _ in 0..8 {
            let Some(bv) = self.resolve_bound_value_of_slice(eff_mod, eff_fn, r.clone(), &eff_env)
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
                    r = self.trim_ir_range(cm, cf, cr);
                    eff_env = *cenv;
                }
                _ => break,
            }
        }

        // Parse inline object literal `Object; (<val_slice>; DefineField(key_c))*`
        let fields = {
            let func = &self.prog.modules[eff_mod].tree.functions[eff_fn];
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

        for (prop_name, val_range) in fields {
            let Some(prop_id) = host_style_prop_id(&prop_name) else {
                return Err(format!(
                    "PUI504: unknown PocketJS style property `{prop_name}`"
                ));
            };
            let num_slot = unit.alloc_num_slot();
            for is_patch in [false, true] {
                self.emit_expr_slice(
                    unit,
                    is_patch,
                    eff_mod,
                    eff_fn,
                    val_range.clone(),
                    &mut eff_env,
                )?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
                let qb_loc = if is_patch { unit.p_qb } else { unit.m_qb };
                let v_loc = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                b.emit(Instruction::PutLocal(v_loc));

                if is_patch {
                    if self.direct_host.is_some() {
                        Self::emit_bump_cost(b, self.k.cost, 1, 1)?;
                    } else {
                        let rbe_cv = b.capture_parent_local(
                            self.k.record_binding_eval,
                            "__pui_recordBindingEval",
                            false,
                            false,
                        )?;
                        b.emit(Instruction::GetVarRef(rbe_cv));
                        b.push_i32(1);
                        b.emit(Instruction::Call(1));
                        b.emit(Instruction::Drop);
                    }
                }

                let same_lbl = b.new_label();
                b.emit(Instruction::GetLocal(v_loc));
                b.emit(Instruction::TypeOf);
                b.push_str("number")?;
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfFalse, same_lbl);

                if is_patch {
                    Self::emit_read_nums_slot(b, self.k.nums, qb_loc, num_slot)?;
                    b.emit(Instruction::GetLocal(v_loc));
                    b.emit(Instruction::StrictEq);
                    b.emit_jump(JumpOp::IfTrue, same_lbl);
                }

                Self::emit_write_nums_slot(b, self.k.nums, qb_loc, num_slot, |b2| {
                    b2.emit(Instruction::GetLocal(v_loc));
                    Ok(())
                })?;
                if let Some(dh) = self.direct_host {
                    Self::emit_bump_cost(b, self.k.cost, 2, 1)?;
                    let pr_cv = b.capture_parent_local(dh.prop, "__pui_h_prop", false, false)?;
                    b.emit(Instruction::GetVarRef(pr_cv));
                } else {
                    let pr_cv = b.capture_parent_local(self.k.prop, "__pui_prop", false, false)?;
                    b.emit(Instruction::GetVarRef(pr_cv));
                }
                Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
                b.push_i32(prop_id);
                b.emit(Instruction::GetLocal(v_loc));
                b.emit(Instruction::Call(3));
                b.emit(Instruction::Drop);
                b.bind_label(same_lbl)?;
            }
        }
        Ok(())
    }

    fn emit_numeric_prop_binding(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        prop_id: i32,
        num_slot: usize,
        val: &FrontEndJsxAttrValue,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            self.emit_attr_value_expr(unit, is_patch, mod_id, owner_fn, val, env)?;
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
            let qb_loc = if is_patch { unit.p_qb } else { unit.m_qb };
            let v_loc = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
            b.emit(Instruction::PutLocal(v_loc));

            let skip_lbl = b.new_label();
            b.emit(Instruction::GetLocal(v_loc));
            b.emit(Instruction::TypeOf);
            b.push_str("number")?;
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, skip_lbl);

            if is_patch {
                Self::emit_read_nums_slot(b, self.k.nums, qb_loc, num_slot)?;
                b.emit(Instruction::GetLocal(v_loc));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, skip_lbl);
            }

            Self::emit_write_nums_slot(b, self.k.nums, qb_loc, num_slot, |b2| {
                b2.emit(Instruction::GetLocal(v_loc));
                Ok(())
            })?;
            let pr_cv = b.capture_parent_local(self.k.prop, "__pui_prop", false, false)?;
            b.emit(Instruction::GetVarRef(pr_cv));
            Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
            b.push_i32(prop_id);
            b.emit(Instruction::GetLocal(v_loc));
            b.emit(Instruction::Call(3));
            b.emit(Instruction::Drop);
            b.bind_label(skip_lbl)?;
        }
        Ok(())
    }

    fn emit_debug_name_attr(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        val: &FrontEndJsxAttrValue,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let sdn_cv = unit.mount.capture_parent_local(
            self.k.set_debug_name,
            "__pui_setNodeDebugName",
            false,
            false,
        )?;
        let m_nb = unit.m_nb;
        let nodes_k = self.k.nodes;
        let val_t = unit
            .mount
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        self.emit_attr_value_expr(unit, false, mod_id, owner_fn, val, env)?;
        unit.mount.emit(Instruction::PutLocal(val_t));
        unit.mount.emit(Instruction::GetVarRef(sdn_cv));
        Self::emit_read_nodes_slot(&mut unit.mount, nodes_k, m_nb, node_slot)?;
        unit.mount.emit(Instruction::GetLocal(val_t));
        unit.mount.emit(Instruction::Call(2));
        unit.mount.emit(Instruction::Drop);
        Ok(())
    }

    fn emit_hit_rect_attr(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        val: &FrontEndJsxAttrValue,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let shr_cv = unit.mount.capture_parent_local(
            self.k.set_hit_rect,
            "__pui_setNodeHitRect",
            false,
            false,
        )?;
        let m_nb = unit.m_nb;
        let nodes_k = self.k.nodes;
        let val_t = unit
            .mount
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        self.emit_attr_value_expr(unit, false, mod_id, owner_fn, val, env)?;
        unit.mount.emit(Instruction::PutLocal(val_t));
        unit.mount.emit(Instruction::GetVarRef(shr_cv));
        Self::emit_read_nodes_slot(&mut unit.mount, nodes_k, m_nb, node_slot)?;
        unit.mount.emit(Instruction::GetLocal(val_t));
        unit.mount.emit(Instruction::Call(2));
        unit.mount.emit(Instruction::Drop);
        Ok(())
    }

    fn emit_focusable_attr(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        val_opt: Option<&FrontEndJsxAttrValue>,
        force_true: bool,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let sf_cv = unit.mount.capture_parent_local(
            self.k.set_focusable,
            "__pui_setNodeFocusable",
            false,
            false,
        )?;
        let f_tmp = unit
            .mount
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        if force_true {
            unit.mount.push_bool(true);
        } else if let Some(v) = val_opt {
            self.emit_attr_value_expr(unit, false, mod_id, owner_fn, v, env)?;
            unit.mount.emit(Instruction::Not);
            unit.mount.emit(Instruction::Not);
        } else {
            unit.mount.push_bool(false);
        }
        unit.mount.emit(Instruction::PutLocal(f_tmp));

        let sc_tmp = unit
            .mount
            .alloc_local(None, false, false, TsTypeHint::Number)?;
        if let Some(sc_bv) = env.focus_scope_arg.clone() {
            self.emit_bound_value(unit, false, &sc_bv)?;
        } else {
            unit.mount.push_i32(0);
        }
        unit.mount.emit(Instruction::PutLocal(sc_tmp));

        unit.mount.emit(Instruction::GetVarRef(sf_cv));
        Self::emit_read_nodes_slot(&mut unit.mount, self.k.nodes, unit.m_nb, node_slot)?;
        unit.mount.emit(Instruction::GetLocal(f_tmp));
        unit.mount.emit(Instruction::GetLocal(sc_tmp));
        unit.mount.push_i32(env.focus_grid_cols);
        unit.mount.emit(Instruction::Call(4));
        unit.mount.emit(Instruction::Drop);
        Ok(())
    }

    fn emit_image_src_attr(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        val: &FrontEndJsxAttrValue,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let tex_slot = unit.alloc_num_slot();
        for is_patch in [false, true] {
            self.emit_attr_value_expr(unit, is_patch, mod_id, owner_fn, val, env)?;
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
            let qb_loc = if is_patch { unit.p_qb } else { unit.m_qb };
            let raw_t = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
            let tex_t = b.alloc_local(None, false, false, TsTypeHint::Number)?;
            b.emit(Instruction::PutLocal(raw_t));
            let rt_cv = b.capture_parent_local(
                self.k.resolve_texture,
                "__pui_resolveTextureHandle",
                false,
                false,
            )?;
            b.emit(Instruction::GetVarRef(rt_cv));
            b.emit(Instruction::GetLocal(raw_t));
            b.emit(Instruction::Call(1));
            b.emit(Instruction::PutLocal(tex_t));

            let same_lbl = b.new_label();
            if is_patch {
                Self::emit_read_nums_slot(b, self.k.nums, qb_loc, tex_slot)?;
                b.emit(Instruction::GetLocal(tex_t));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, same_lbl);
            }

            Self::emit_write_nums_slot(b, self.k.nums, qb_loc, tex_slot, |b2| {
                b2.emit(Instruction::GetLocal(tex_t));
                Ok(())
            })?;
            let im_cv = b.capture_parent_local(self.k.image, "__pui_image", false, false)?;
            b.emit(Instruction::GetVarRef(im_cv));
            Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
            b.emit(Instruction::GetLocal(tex_t));
            b.emit(Instruction::Call(2));
            b.emit(Instruction::Drop);
            b.bind_label(same_lbl)?;
        }
        Ok(())
    }

    fn flatten_text_children(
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

    fn emit_text_element_content(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        children: &[FrontEndJsxChild],
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let mut flat_children = Vec::with_capacity(children.len());
        self.flatten_text_children(mod_id, children, &mut flat_children);
        let children = &flat_children;
        if children.is_empty() {
            return Ok(());
        }
        // Check if all children are static text literals!
        let mut all_static = true;
        let mut static_buf = String::new();
        for ch in children {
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
                if let Some(dh) = self.direct_host {
                    Self::emit_bump_cost(&mut unit.mount, self.k.cost, 2, 1)?;
                    let nid_loc = unit
                        .mount
                        .alloc_local(None, false, false, TsTypeHint::Number)?;
                    Self::emit_read_nodes_slot(
                        &mut unit.mount,
                        self.k.nodes,
                        unit.m_nb,
                        node_slot,
                    )?;
                    unit.mount.emit(Instruction::PutLocal(nid_loc));
                    let tx_cv =
                        unit.mount
                            .capture_parent_local(dh.text, "__pui_h_text", false, false)?;
                    unit.mount.emit(Instruction::GetVarRef(tx_cv));
                    unit.mount.emit(Instruction::GetLocal(nid_loc));
                    unit.mount.push_str(&static_buf)?;
                    unit.mount.emit(Instruction::Call(2));
                    unit.mount.emit(Instruction::Drop);
                } else {
                    let tx_cv =
                        unit.mount
                            .capture_parent_local(self.k.text, "__pui_text", false, false)?;
                    unit.mount.emit(Instruction::GetVarRef(tx_cv));
                    Self::emit_read_nodes_slot(
                        &mut unit.mount,
                        self.k.nodes,
                        unit.m_nb,
                        node_slot,
                    )?;
                    unit.mount.push_str(&static_buf)?;
                    unit.mount.emit(Instruction::Call(2));
                    unit.mount.emit(Instruction::Drop);
                }
            }
            return Ok(());
        }

        // Fast `E3` Zero-Allocation Raw-Operand Caching & Fused `ConcatN` -> `CallPerceus(DROP_MASK)` (`HostEncoding::Direct`):
        // Instead of allocating a formatted string on every `patch` and storing it in `__pui_VALS` (which turns every
        // previous frame's formatted string into GC garbage), decompose `<Text>` children (including template literals,
        // `+` string chains, and ternaries of templates/literals) into raw scalar/string operands:
        // 1. Cache ONLY the raw operand values (`1..=6` `VALS` slots: numbers, booleans, static strings, or model strings).
        // 2. On `patch`, compare raw operands FIRST (`0` string allocations & `0` host calls when unchanged!).
        // 3. When changed, push `(ui_setText, nid_loc, <fused Add chain>)` directly onto the operand stack so `perceus.rs`
        //    lowers it to `Opcode::ConcatN(c = 1)` + `Opcode::CallPerceus(drop_temp_mask = 0b10)`, reclaiming the transient
        //    `JsString` immediately upon return with `0` surviving heap bytes (`E3`)!
        if let Some(dh) = self.direct_host
            && let Some(chunks) = self.try_decompose_direct_text_chunks(mod_id, owner_fn, children)
        {
            self.emit_direct_e3_text_chunks(
                unit, mod_id, owner_fn, node_slot, dh.text, &chunks, env,
            )?;
            return Ok(());
        }

        let txt_val_slot = unit.alloc_val_slot();
        for is_patch in [false, true] {
            let acc_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Primitive)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Primitive)?
            };
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_str("")?;
                b.emit(Instruction::PutLocal(acc_loc));
            }
            for ch in children {
                match ch {
                    FrontEndJsxChild::Text { value, .. } => {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::GetLocal(acc_loc));
                        b.push_str(value)?;
                        b.emit(Instruction::Add);
                        b.emit(Instruction::PutLocal(acc_loc));
                    }
                    FrontEndJsxChild::Expr {
                        mark_expr_id: Some(eid),
                        ..
                    } => {
                        if let Some(raw) =
                            self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                                &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                                *eid,
                            )
                        {
                            let r = self.trim_ir_range(mod_id, owner_fn, raw);
                            self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, r, env)?;
                            let b = if is_patch {
                                &mut unit.patch
                            } else {
                                &mut unit.mount
                            };
                            let part_t = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                            b.emit(Instruction::PutLocal(part_t));
                            let skip_part = b.new_label();
                            b.emit(Instruction::GetLocal(part_t));
                            b.emit(Instruction::IsUndefinedOrNull);
                            b.emit_jump(JumpOp::IfTrue, skip_part);
                            b.emit(Instruction::GetLocal(part_t));
                            b.emit(Instruction::TypeOf);
                            b.push_str("boolean")?;
                            b.emit(Instruction::StrictEq);
                            b.emit_jump(JumpOp::IfTrue, skip_part);
                            b.emit(Instruction::GetLocal(acc_loc));
                            b.emit(Instruction::GetLocal(part_t));
                            b.emit(Instruction::Add);
                            b.emit(Instruction::PutLocal(acc_loc));
                            b.bind_label(skip_part)?;
                        }
                    }
                    _ => {}
                }
            }

            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
            let vb_loc = if is_patch { unit.p_vb } else { unit.m_vb };

            if is_patch {
                let rbe_cv = b.capture_parent_local(
                    self.k.record_binding_eval,
                    "__pui_recordBindingEval",
                    false,
                    false,
                )?;
                b.emit(Instruction::GetVarRef(rbe_cv));
                b.push_i32(1);
                b.emit(Instruction::Call(1));
                b.emit(Instruction::Drop);
            }

            let same_lbl = b.new_label();
            if is_patch {
                Self::emit_read_vals_slot(b, self.k.vals, vb_loc, txt_val_slot)?;
                b.emit(Instruction::GetLocal(acc_loc));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, same_lbl);
            }

            Self::emit_write_vals_slot(b, self.k.vals, vb_loc, txt_val_slot, |b2| {
                b2.emit(Instruction::GetLocal(acc_loc));
                Ok(())
            })?;
            let tx_cv = b.capture_parent_local(self.k.text, "__pui_text", false, false)?;
            b.emit(Instruction::GetVarRef(tx_cv));
            Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
            b.emit(Instruction::GetLocal(acc_loc));
            b.emit(Instruction::Call(2));
            b.emit(Instruction::Drop);
            b.bind_label(same_lbl)?;
        }
        Ok(())
    }

    fn try_decompose_direct_text_chunks(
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
                    self.decompose_text_expr_range(mod_id, owner_fn, r, 0, &mut raw_chunks);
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
                DirectTextChunk::Expr(_) => {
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

    fn decompose_text_expr_range(
        &self,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        raw_range: Range<usize>,
        depth: usize,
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
                IrOp::Bytecode(
                    Instruction::Undefined
                    | Instruction::Null
                    | Instruction::PushTrue
                    | Instruction::PushFalse,
                ) => {
                    return;
                }
                _ => {}
            }
        }

        if depth >= 4 {
            out.push(DirectTextChunk::Expr(r));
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
                self.decompose_text_expr_range(mod_id, owner_fn, ar, depth + 1, out);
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
                self.decompose_text_expr_range(mod_id, owner_fn, l_r, depth + 1, out);
                self.decompose_text_expr_range(mod_id, owner_fn, r_r, depth + 1, out);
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
                                &mut t_parts,
                            );
                            self.decompose_text_expr_range(
                                mod_id,
                                owner_fn,
                                else_pc..r.end,
                                depth + 1,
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

        out.push(DirectTextChunk::Expr(r));
    }

    fn emit_normalize_text_part_in_local(b: &mut StackFnBuilder, loc: u16) -> Result<(), String> {
        let keep_lbl = b.new_label();
        let clear_lbl = b.new_label();
        b.emit(Instruction::GetLocal(loc));
        b.emit(Instruction::IsUndefinedOrNull);
        b.emit_jump(JumpOp::IfTrue, clear_lbl);
        b.emit(Instruction::GetLocal(loc));
        b.emit(Instruction::TypeOf);
        b.push_str("boolean")?;
        b.emit(Instruction::StrictEq);
        b.emit_jump(JumpOp::IfFalse, keep_lbl);
        b.bind_label(clear_lbl)?;
        b.push_str("")?;
        b.emit(Instruction::PutLocal(loc));
        b.bind_label(keep_lbl)?;
        Ok(())
    }

    fn emit_direct_e3_text_chunks(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        dh_text_loc: u16,
        chunks: &[DirectTextChunk],
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let mut dyn_val_slots = Vec::new();
        for ch in chunks {
            match ch {
                DirectTextChunk::Static(_) => {}
                DirectTextChunk::Expr(_) => dyn_val_slots.push(unit.alloc_val_slot()),
                DirectTextChunk::Cond {
                    then_parts,
                    else_parts,
                    ..
                } => {
                    let k = then_parts.len().max(else_parts.len()).max(1);
                    for _ in 0..k {
                        dyn_val_slots.push(unit.alloc_val_slot());
                    }
                }
            }
        }

        for is_patch in [false, true] {
            enum ConcatPiece {
                Static(String),
                Local(u16),
            }
            let mut op_locs: Vec<u16> = Vec::with_capacity(dyn_val_slots.len());
            let mut pieces: Vec<ConcatPiece> = Vec::new();

            for ch in chunks {
                match ch {
                    DirectTextChunk::Static(s) => {
                        pieces.push(ConcatPiece::Static(s.clone()));
                    }
                    DirectTextChunk::Expr(r) => {
                        self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, r.clone(), env)?;
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let loc = b.alloc_local(None, false, false, TsTypeHint::Primitive)?;
                        b.emit(Instruction::PutLocal(loc));
                        Self::emit_normalize_text_part_in_local(b, loc)?;
                        op_locs.push(loc);
                        pieces.push(ConcatPiece::Local(loc));
                    }
                    DirectTextChunk::Cond {
                        cond,
                        then_parts,
                        else_parts,
                    } => {
                        let k = then_parts.len().max(else_parts.len()).max(1);
                        let mut branch_locs = Vec::with_capacity(k);
                        {
                            let b = if is_patch {
                                &mut unit.patch
                            } else {
                                &mut unit.mount
                            };
                            for _ in 0..k {
                                let loc =
                                    b.alloc_local(None, false, false, TsTypeHint::Primitive)?;
                                branch_locs.push(loc);
                                op_locs.push(loc);
                                pieces.push(ConcatPiece::Local(loc));
                            }
                        }
                        self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, cond.clone(), env)?;
                        let (else_lbl, end_lbl) = {
                            let b = if is_patch {
                                &mut unit.patch
                            } else {
                                &mut unit.mount
                            };
                            let el = b.new_label();
                            let dn = b.new_label();
                            b.emit_jump(JumpOp::IfFalse, el);
                            (el, dn)
                        };
                        for (slot_i, &branch_loc) in branch_locs.iter().enumerate().take(k) {
                            match then_parts.get(slot_i) {
                                Some(DirectTextChunk::Static(s)) => {
                                    let b = if is_patch {
                                        &mut unit.patch
                                    } else {
                                        &mut unit.mount
                                    };
                                    b.push_str(s)?;
                                    b.emit(Instruction::PutLocal(branch_loc));
                                }
                                Some(DirectTextChunk::Expr(r)) => {
                                    self.emit_expr_slice(
                                        unit,
                                        is_patch,
                                        mod_id,
                                        owner_fn,
                                        r.clone(),
                                        env,
                                    )?;
                                    let b = if is_patch {
                                        &mut unit.patch
                                    } else {
                                        &mut unit.mount
                                    };
                                    b.emit(Instruction::PutLocal(branch_loc));
                                    Self::emit_normalize_text_part_in_local(b, branch_loc)?;
                                }
                                _ => {
                                    let b = if is_patch {
                                        &mut unit.patch
                                    } else {
                                        &mut unit.mount
                                    };
                                    b.push_str("")?;
                                    b.emit(Instruction::PutLocal(branch_loc));
                                }
                            }
                        }
                        {
                            let b = if is_patch {
                                &mut unit.patch
                            } else {
                                &mut unit.mount
                            };
                            b.emit_jump(JumpOp::Goto, end_lbl);
                            b.bind_label(else_lbl)?;
                        }
                        #[allow(clippy::needless_range_loop)]
                        for slot_i in 0..k {
                            match else_parts.get(slot_i) {
                                Some(DirectTextChunk::Static(s)) => {
                                    let b = if is_patch {
                                        &mut unit.patch
                                    } else {
                                        &mut unit.mount
                                    };
                                    b.push_str(s)?;
                                    b.emit(Instruction::PutLocal(branch_locs[slot_i]));
                                }
                                Some(DirectTextChunk::Expr(r)) => {
                                    self.emit_expr_slice(
                                        unit,
                                        is_patch,
                                        mod_id,
                                        owner_fn,
                                        r.clone(),
                                        env,
                                    )?;
                                    let b = if is_patch {
                                        &mut unit.patch
                                    } else {
                                        &mut unit.mount
                                    };
                                    b.emit(Instruction::PutLocal(branch_locs[slot_i]));
                                    Self::emit_normalize_text_part_in_local(
                                        b,
                                        branch_locs[slot_i],
                                    )?;
                                }
                                _ => {
                                    let b = if is_patch {
                                        &mut unit.patch
                                    } else {
                                        &mut unit.mount
                                    };
                                    b.push_str("")?;
                                    b.emit(Instruction::PutLocal(branch_locs[slot_i]));
                                }
                            }
                        }
                        {
                            let b = if is_patch {
                                &mut unit.patch
                            } else {
                                &mut unit.mount
                            };
                            b.bind_label(end_lbl)?;
                        }
                    }
                }
            }

            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
            let vb_loc = if is_patch { unit.p_vb } else { unit.m_vb };

            let same_lbl = b.new_label();
            if is_patch {
                Self::emit_bump_cost(b, self.k.cost, 1, 1)?;
                let changed_lbl = b.new_label();
                for (d_idx, &op_loc) in op_locs.iter().enumerate() {
                    Self::emit_read_vals_slot(b, self.k.vals, vb_loc, dyn_val_slots[d_idx])?;
                    b.emit(Instruction::GetLocal(op_loc));
                    b.emit(Instruction::StrictNeq);
                    b.emit_jump(JumpOp::IfTrue, changed_lbl);
                }
                b.emit_jump(JumpOp::Goto, same_lbl);
                b.bind_label(changed_lbl)?;
            }

            for (d_idx, &op_loc) in op_locs.iter().enumerate() {
                Self::emit_write_vals_slot(b, self.k.vals, vb_loc, dyn_val_slots[d_idx], |b2| {
                    b2.emit(Instruction::GetLocal(op_loc));
                    Ok(())
                })?;
            }

            Self::emit_bump_cost(b, self.k.cost, 2, 1)?;
            let nid_loc = b.alloc_local(None, false, false, TsTypeHint::Number)?;
            Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
            b.emit(Instruction::PutLocal(nid_loc));
            let tx_cv = b.capture_parent_local(dh_text_loc, "__pui_h_text", false, false)?;

            if pieces.len() == 1
                && let ConcatPiece::Local(only_loc) = pieces[0]
            {
                // Single dynamic value (`<Text>{c.name}</Text>` or `<Text>{m.count}</Text>`):
                // If already a string, pass directly with 0 allocations; otherwise fuse `"" + only_loc` -> `CallPerceus(DROP_MASK)`!
                let not_str_lbl = b.new_label();
                let call_done_lbl = b.new_label();
                b.emit(Instruction::GetLocal(only_loc));
                b.emit(Instruction::TypeOf);
                b.push_str("string")?;
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfFalse, not_str_lbl);

                b.emit(Instruction::GetVarRef(tx_cv));
                b.emit(Instruction::GetLocal(nid_loc));
                b.emit(Instruction::GetLocal(only_loc));
                b.emit(Instruction::Call(2));
                b.emit(Instruction::Drop);
                b.emit_jump(JumpOp::Goto, call_done_lbl);

                b.bind_label(not_str_lbl)?;
                b.emit(Instruction::GetVarRef(tx_cv));
                b.emit(Instruction::GetLocal(nid_loc));
                b.push_str("")?;
                b.emit(Instruction::GetLocal(only_loc));
                b.emit(Instruction::Add);
                b.emit(Instruction::Call(2));
                b.emit(Instruction::Drop);
                b.bind_label(call_done_lbl)?;
            } else {
                // Multi-part fused `ConcatN` -> `CallPerceus(drop_temp_mask = 0b10)` (`E3`!)
                b.emit(Instruction::GetVarRef(tx_cv));
                b.emit(Instruction::GetLocal(nid_loc));
                let mut iter = pieces.into_iter();
                match iter.next() {
                    Some(ConcatPiece::Static(s0)) => {
                        b.push_str(&s0)?;
                    }
                    Some(ConcatPiece::Local(l0)) => {
                        b.push_str("")?;
                        b.emit(Instruction::GetLocal(l0));
                        b.emit(Instruction::Add);
                    }
                    None => {
                        b.push_str("")?;
                    }
                }
                for piece in iter {
                    match piece {
                        ConcatPiece::Static(s) => b.push_str(&s)?,
                        ConcatPiece::Local(l) => b.emit(Instruction::GetLocal(l)),
                    }
                    b.emit(Instruction::Add);
                }
                b.emit(Instruction::Call(2));
                b.emit(Instruction::Drop);
            }

            b.bind_label(same_lbl)?;
        }
        Ok(())
    }

    fn emit_text_input_wiring(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        inner_text_slot: usize,
        value_attr: Option<&FrontEndJsxAttrValue>,
        placeholder_attr: Option<&FrontEndJsxAttrValue>,
        is_password: bool,
        is_disabled: bool,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let disp_val_slot = unit.alloc_val_slot();
        let raw_val_slot = unit.alloc_val_slot();

        for is_patch in [false, true] {
            let v_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Primitive)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Primitive)?
            };
            if let Some(va) = value_attr {
                self.emit_attr_value_expr(unit, is_patch, mod_id, owner_fn, va, env)?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_str("")?;
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(v_loc));
            } else {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_str("")?;
                b.emit(Instruction::PutLocal(v_loc));
            }

            let ph_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Primitive)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Primitive)?
            };
            if let Some(pa) = placeholder_attr {
                self.emit_attr_value_expr(unit, is_patch, mod_id, owner_fn, pa, env)?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_str("")?;
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(ph_loc));
            } else {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_str("")?;
                b.emit(Instruction::PutLocal(ph_loc));
            }

            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
            let vb_loc = if is_patch { unit.p_vb } else { unit.m_vb };

            Self::emit_write_vals_slot(b, self.k.vals, vb_loc, raw_val_slot, |b2| {
                b2.emit(Instruction::GetLocal(v_loc));
                Ok(())
            })?;

            let disp_loc = b.alloc_local(None, false, false, TsTypeHint::Primitive)?;
            let use_ph = b.new_label();
            let disp_ready = b.new_label();
            b.emit(Instruction::GetLocal(v_loc));
            b.get_field("length")?;
            b.push_i32(0);
            b.emit(Instruction::Gt);
            b.emit_jump(JumpOp::IfFalse, use_ph);
            if is_password {
                b.push_str("•")?;
                b.get_field2("repeat")?;
                b.emit(Instruction::GetLocal(v_loc));
                b.get_field("length")?;
                b.emit(Instruction::CallMethod(1));
            } else {
                b.emit(Instruction::GetLocal(v_loc));
            }
            b.emit(Instruction::PutLocal(disp_loc));
            b.emit_jump(JumpOp::Goto, disp_ready);
            b.bind_label(use_ph)?;
            b.emit(Instruction::GetLocal(ph_loc));
            b.emit(Instruction::PutLocal(disp_loc));
            b.bind_label(disp_ready)?;

            let same_lbl = b.new_label();
            if is_patch {
                Self::emit_read_vals_slot(b, self.k.vals, vb_loc, disp_val_slot)?;
                b.emit(Instruction::GetLocal(disp_loc));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, same_lbl);
            }
            Self::emit_write_vals_slot(b, self.k.vals, vb_loc, disp_val_slot, |b2| {
                b2.emit(Instruction::GetLocal(disp_loc));
                Ok(())
            })?;
            let tx_cv = b.capture_parent_local(self.k.text, "__pui_text", false, false)?;
            b.emit(Instruction::GetVarRef(tx_cv));
            Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, inner_text_slot)?;
            b.emit(Instruction::GetLocal(disp_loc));
            b.emit(Instruction::Call(2));
            b.emit(Instruction::Drop);
            b.bind_label(same_lbl)?;
        }

        // Register text input on `mount` with a tiny getter reading `__pui_VALS[vb + raw_val_slot]` (does NOT capture `Arg(0)`!)
        {
            let mut gb = StackFnBuilder::new(Some("__pui_ti_get"));
            let g_vals_cv = gb.capture_parent_local(0, "vals", false, false)?;
            let g_idx_cv = gb.capture_parent_local(1, "idx", false, false)?;
            gb.emit(Instruction::GetVarRef(g_vals_cv));
            gb.emit(Instruction::GetVarRef(g_idx_cv));
            gb.emit(Instruction::GetArrayEl);
            gb.emit(Instruction::Return);
            // Actually even simpler: build a top-level helper `(inst) => __pui_VALS[__pui_valBase(inst) + off]`?
            let _ = gb;
            let getter_name = format!("__pui_ti_get_{}_{raw_val_slot}", unit.unit_id);
            let mut tg = StackFnBuilder::new(Some(&getter_name));
            let vals_cv = tg.capture_parent_local(self.k.vals, "__pui_VALS", true, true)?;
            let vb_cv = tg.capture_parent_local(self.k.val_base, "__pui_valBase", false, false)?;
            let inst_box_loc = self.linker.bundle.alloc_local(
                Some(&format!("__pui_ti_inst_{}_{raw_val_slot}", unit.unit_id)),
                false,
                false,
                TsTypeHint::Number,
            )?;
            let ib_cv = tg.capture_parent_local(inst_box_loc, "__ti_inst", false, false)?;
            tg.emit(Instruction::GetVarRef(vals_cv));
            tg.emit(Instruction::GetVarRef(vb_cv));
            tg.emit(Instruction::GetVarRef(ib_cv));
            tg.emit(Instruction::Call(1));
            if raw_val_slot > 0 {
                tg.push_i32(raw_val_slot as i32);
                tg.emit(Instruction::Add);
            }
            tg.emit(Instruction::GetArrayEl);
            tg.emit(Instruction::Return);
            let tg_uf = tg.finish("__pui_view.ts", self.schemas.clone())?;
            let tg_loc = self.linker.bundle.alloc_local(
                Some(&getter_name),
                false,
                false,
                TsTypeHint::Unknown,
            )?;
            let tg_c = self.linker.bundle.add_child(tg_uf)?;
            self.fn_inits.push((tg_loc, tg_c));

            let ib_m_cv =
                unit.mount
                    .capture_parent_local(inst_box_loc, "__ti_inst", false, false)?;
            unit.mount.emit(Instruction::GetLocal(unit.m_inst));
            unit.mount.emit(Instruction::PutVarRef(ib_m_cv));

            let reg_cv = unit.mount.capture_parent_local(
                self.k.reg_text_input,
                "__pui_registerTextInput",
                false,
                false,
            )?;
            let tg_m_cv = unit
                .mount
                .capture_parent_local(tg_loc, &getter_name, false, false)?;
            unit.mount.emit(Instruction::GetVarRef(reg_cv));
            Self::emit_read_nodes_slot(&mut unit.mount, self.k.nodes, unit.m_nb, node_slot)?;
            unit.mount.emit(Instruction::GetVarRef(tg_m_cv));
            unit.mount.emit(Instruction::Undefined);
            unit.mount.push_bool(is_disabled);
            unit.mount.emit(Instruction::Call(4));
            unit.mount.emit(Instruction::Drop);
        }

        unit.plan_registrations
            .push(PlannedRegistration::TextInput { node_slot });
        Ok(())
    }

    fn emit_scroll_wiring(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        inner_content_slot: usize,
        horizontal: bool,
        content_h: Option<&FrontEndJsxAttrValue>,
        viewport_h: Option<&FrontEndJsxAttrValue>,
        init_off: Option<&FrontEndJsxAttrValue>,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            let ch_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            let vh_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };
            let io_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?
            };

            if let Some(ca) = content_h {
                self.emit_attr_value_expr(unit, is_patch, mod_id, owner_fn, ca, env)?;
            } else {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_i32(600);
            }
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::PutLocal(ch_loc));
            }

            if let Some(va) = viewport_h {
                self.emit_attr_value_expr(unit, is_patch, mod_id, owner_fn, va, env)?;
            } else {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_i32(466);
            }
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::PutLocal(vh_loc));
            }

            if let Some(ia) = init_off {
                self.emit_attr_value_expr(unit, is_patch, mod_id, owner_fn, ia, env)?;
            } else {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_i32(0);
            }
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::PutLocal(io_loc));
            }

            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let nb_loc = if is_patch { unit.p_nb } else { unit.m_nb };
            let rs_cv = b.capture_parent_local(
                self.k.reg_scroll,
                "__pui_registerScrollContainer",
                false,
                false,
            )?;
            b.emit(Instruction::GetVarRef(rs_cv));
            Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
            Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, inner_content_slot)?;
            b.push_bool(horizontal);
            b.emit(Instruction::GetLocal(ch_loc));
            b.emit(Instruction::GetLocal(vh_loc));
            b.emit(Instruction::Sub);
            b.push_i32(24);
            b.emit(Instruction::GetLocal(io_loc));
            b.emit(Instruction::Call(6));
            b.emit(Instruction::Drop);
        }

        unit.plan_registrations
            .push(PlannedRegistration::Scroll { node_slot });
        Ok(())
    }

    fn emit_attr_value_expr(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        val: &FrontEndJsxAttrValue,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        match val {
            FrontEndJsxAttrValue::BoolShorthand => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_bool(true);
            }
            FrontEndJsxAttrValue::String { value, .. } => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_str(value)?;
            }
            FrontEndJsxAttrValue::Expr {
                mark_expr_id: Some(eid),
                ..
            } => {
                if let Some(raw) = self.prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                    &self.prog.modules[mod_id].tree.functions[owner_fn].ops,
                    *eid,
                ) {
                    let r = self.trim_ir_range(mod_id, owner_fn, raw);
                    self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, r, env)?;
                } else {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::Undefined);
                }
            }
            _ => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::Undefined);
            }
        }
        Ok(())
    }

    // ========================================================================
    // Component Preamble Statements (`local({ ... })` & Derived `const`) + IR Translator
    // ========================================================================

    fn emit_preamble_statements(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        // First scan `range` for `local({ k0: e0, ... }); InitializeLocal|PutLocal(dst_loc)` declarations!
        let mut skip_ranges: Vec<Range<usize>> = Vec::new();
        let mut cursor = range.start;
        while cursor < range.end {
            if let Some((stmt_end, dst_loc, local_fields)) =
                self.try_match_local_hook_decl(mod_id, fn_id, cursor, range.end)
            {
                let mut field_map = BTreeMap::new();
                for (fname, val_slice) in local_fields {
                    // Infer scalar kind (`String`, `Bool`, `Number`, or non-scalar `Val`)
                    let kind = self.infer_local_init_kind(mod_id, fn_id, val_slice.clone(), env);
                    match kind {
                        0 => {
                            let off = unit.alloc_loc_num_slot();
                            self.emit_expr_slice(unit, false, mod_id, fn_id, val_slice, env)?;
                            let v_t =
                                unit.mount
                                    .alloc_local(None, false, false, TsTypeHint::Number)?;
                            unit.mount.emit(Instruction::PutLocal(v_t));
                            let ln_cv = unit.mount.capture_parent_local(
                                self.k.loc_nums,
                                "__pui_LOC_NUMS",
                                true,
                                false,
                            )?;
                            unit.mount.emit(Instruction::GetVarRef(ln_cv));
                            unit.mount.emit(Instruction::GetLocal(unit.m_lnb));
                            if off > 0 {
                                unit.mount.push_i32(off as i32);
                                unit.mount.emit(Instruction::Add);
                            }
                            unit.mount.emit(Instruction::GetLocal(v_t));
                            unit.mount.emit(Instruction::PutArrayEl);
                            field_map.insert(
                                fname,
                                LocalFieldSlot::Num {
                                    off,
                                    is_bool: false,
                                },
                            );
                        }
                        1 => {
                            let off = unit.alloc_loc_num_slot();
                            self.emit_expr_slice(unit, false, mod_id, fn_id, val_slice, env)?;
                            let v_t =
                                unit.mount
                                    .alloc_local(None, false, false, TsTypeHint::Unknown)?;
                            unit.mount.emit(Instruction::PutLocal(v_t));
                            let ln_cv = unit.mount.capture_parent_local(
                                self.k.loc_nums,
                                "__pui_LOC_NUMS",
                                true,
                                false,
                            )?;
                            unit.mount.emit(Instruction::GetVarRef(ln_cv));
                            unit.mount.emit(Instruction::GetLocal(unit.m_lnb));
                            if off > 0 {
                                unit.mount.push_i32(off as i32);
                                unit.mount.emit(Instruction::Add);
                            }
                            let f_l = unit.mount.new_label();
                            let d_l = unit.mount.new_label();
                            unit.mount.emit(Instruction::GetLocal(v_t));
                            unit.mount.emit_jump(JumpOp::IfFalse, f_l);
                            unit.mount.push_i32(1);
                            unit.mount.emit_jump(JumpOp::Goto, d_l);
                            unit.mount.bind_label(f_l)?;
                            unit.mount.push_i32(0);
                            unit.mount.bind_label(d_l)?;
                            unit.mount.emit(Instruction::PutArrayEl);
                            field_map.insert(fname, LocalFieldSlot::Num { off, is_bool: true });
                        }
                        2 => {
                            let off = unit.alloc_loc_str_slot();
                            self.emit_expr_slice(unit, false, mod_id, fn_id, val_slice, env)?;
                            let v_t = unit.mount.alloc_local(
                                None,
                                false,
                                false,
                                TsTypeHint::Primitive,
                            )?;
                            unit.mount.push_str("")?;
                            unit.mount.emit(Instruction::Add);
                            unit.mount.emit(Instruction::PutLocal(v_t));
                            let ls_cv = unit.mount.capture_parent_local(
                                self.k.loc_strs,
                                "__pui_LOC_STRS",
                                true,
                                true,
                            )?;
                            unit.mount.emit(Instruction::GetVarRef(ls_cv));
                            unit.mount.emit(Instruction::GetLocal(unit.m_lsb));
                            if off > 0 {
                                unit.mount.push_i32(off as i32);
                                unit.mount.emit(Instruction::Add);
                            }
                            unit.mount.emit(Instruction::GetLocal(v_t));
                            unit.mount.emit(Instruction::PutArrayEl);
                            field_map.insert(fname, LocalFieldSlot::Str { off });
                        }
                        _ => {
                            let off = unit.alloc_val_slot();
                            self.emit_expr_slice(unit, false, mod_id, fn_id, val_slice, env)?;
                            let v_t =
                                unit.mount
                                    .alloc_local(None, false, false, TsTypeHint::Unknown)?;
                            unit.mount.emit(Instruction::PutLocal(v_t));
                            Self::emit_write_vals_slot(
                                &mut unit.mount,
                                self.k.vals,
                                unit.m_vb,
                                off,
                                |b2| {
                                    b2.emit(Instruction::GetLocal(v_t));
                                    Ok(())
                                },
                            )?;
                            field_map.insert(fname, LocalFieldSlot::Val { off });
                        }
                    }
                }
                env.locals
                    .insert(dst_loc, BoundValue::LocalRecord { fields: field_map });
                skip_ranges.push(cursor..stmt_end);
                cursor = stmt_end;
                continue;
            }
            cursor += 1;
        }

        // Emit remaining preamble instructions into both `mount` and `patch`!
        let mut p = range.start;
        while p < range.end {
            if let Some(sr) = skip_ranges.iter().find(|r| r.start == p) {
                p = sr.end;
                continue;
            }
            // Skip leading `SetLocalUninitialized` / `EnterScope` / `UiMark` before matching symbolic aliases or `const { ... } = props;`
            let is_noop_head = matches!(
                self.prog.modules[mod_id].tree.functions[fn_id].ops[p].op,
                IrOp::UiMark(_)
                    | IrOp::EnterScope(_)
                    | IrOp::LeaveScope(_)
                    | IrOp::Bytecode(Instruction::SetLocalUninitialized(_))
            );
            if is_noop_head {
                p += 1;
                continue;
            }

            // Check for `const { m, route } = props;` object destructuring of `BoundValue::PropsObject`!
            if let Some(destr_end) =
                self.try_apply_preamble_props_destructuring(mod_id, fn_id, p, range.end, env)
            {
                p = destr_end;
                continue;
            }

            // Check for `const found = find(linearArr, (it) => ...);`: lower via `findIndex` into an
            // integer local + `BoundValue::FoundLinearElem` so zero linear element structs enter a local!
            if let Some(find_end) =
                self.try_emit_preamble_linear_find(unit, mod_id, fn_id, p, range.end, env)?
            {
                p = find_end;
                continue;
            }

            // Check for `const subSlice = m.sub;` or `const topEntry = props.nav.entries[len - 1];`
            // linear model slice alias: bind symbolically in `env.locals` so no linear sub-object
            // is stored in a `StackFnBuilder` local!
            if let Some((alias_end, dst_loc, alias_bv)) =
                self.try_match_symbolic_preamble_alias(mod_id, fn_id, p, range.end, env)
            {
                env.locals.insert(dst_loc, alias_bv);
                p = alias_end;
                continue;
            }

            // Otherwise emit statement/block up to next top-level boundary into `mount` and `patch`
            let seg_end = skip_ranges
                .iter()
                .filter(|r| r.start > p)
                .map(|r| r.start)
                .min()
                .unwrap_or(range.end);
            // Stop early at a top-level statement boundary (outside any live forward jump) if there
            // is a symbolic alias, linear `find`, or props destructuring inside `p..seg_end`.
            let mut next_stop = seg_end;
            let mut furthest_jump = p;
            for scan in (p + 1)..seg_end {
                if let IrOp::Bytecode(
                    Instruction::Goto(t)
                    | Instruction::IfFalse(t)
                    | Instruction::IfTrue(t)
                    | Instruction::Catch(t),
                ) = self.prog.modules[mod_id].tree.functions[fn_id].ops[scan - 1].op
                {
                    furthest_jump = furthest_jump.max(t as usize);
                }
                if scan < furthest_jump {
                    continue;
                }
                if self
                    .try_match_symbolic_preamble_alias(mod_id, fn_id, scan, seg_end, env)
                    .is_some()
                    || self
                        .try_peek_preamble_linear_find(mod_id, fn_id, scan, seg_end, env)
                        .is_some()
                    || self
                        .try_peek_preamble_props_destructuring_end(
                            mod_id, fn_id, scan, seg_end, env,
                        )
                        .is_some()
                {
                    next_stop = scan;
                    break;
                }
            }
            for is_patch in [false, true] {
                self.emit_expr_slice(unit, is_patch, mod_id, fn_id, p..next_stop, env)?;
            }
            p = next_stop;
        }
        // Attach accumulated preamble Domain-0 read paths onto all `PreambleLocal`s and `FoundLinearElem`s
        // owned by this unit so child region units (`<Show>`, `<Switch>`, `<For>`) reading them inherit their dirty mask!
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
        Ok(())
    }

    fn try_peek_preamble_linear_find(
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

    fn try_emit_preamble_linear_find(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        fn_id: FunctionId,
        start: usize,
        limit: usize,
        env: &mut ViewEnv,
    ) -> Result<Option<usize>, String> {
        let Some((stmt_end, dst, call_range, arr_range)) =
            self.try_peek_preamble_linear_find(mod_id, fn_id, start, limit, env)
        else {
            return Ok(None);
        };
        let mount_idx_loc = unit
            .mount
            .alloc_local(None, false, false, TsTypeHint::Number)?;
        let patch_idx_loc = unit
            .patch
            .alloc_local(None, false, false, TsTypeHint::Number)?;
        let relay_name = format!("__pui_find_idx_{}_{}", unit.unit_id, dst);
        let relay_idx_bundle_loc =
            self.linker
                .bundle
                .alloc_local(Some(&relay_name), false, false, TsTypeHint::Number)?;
        self.linker.bundle.push_i32(-1);
        self.linker
            .bundle
            .emit(Instruction::PutLocal(relay_idx_bundle_loc));

        let before_reads = unit.read_paths_d0.clone();
        for is_patch in [false, true] {
            let emitted = self.try_emit_inline_borrow_array_op_inner(
                unit,
                is_patch,
                mod_id,
                fn_id,
                call_range.start,
                call_range.end,
                env,
                Some(IntrinsicKind::FindIndex),
            )?;
            debug_assert!(emitted.is_some());
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let idx_loc = if is_patch {
                patch_idx_loc
            } else {
                mount_idx_loc
            };
            b.emit(Instruction::SetLocal(idx_loc));
            let rcv = b.capture_parent_local(relay_idx_bundle_loc, &relay_name, false, false)?;
            b.emit(Instruction::PutVarRef(rcv));
        }

        let deps_d0: BTreeSet<ModelPath> = unit
            .read_paths_d0
            .difference(&before_reads)
            .cloned()
            .collect();
        let snap_env = env.clone();
        env.locals.insert(
            dst,
            BoundValue::FoundLinearElem {
                mod_id,
                fn_id,
                arr_range,
                env: Box::new(snap_env),
                owner_unit_id: unit.unit_id,
                mount_idx_loc,
                patch_idx_loc,
                relay_idx_bundle_loc,
                deps_d0,
            },
        );
        Ok(Some(stmt_end))
    }

    fn try_peek_preamble_props_destructuring_end(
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

    fn try_apply_preamble_props_destructuring(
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
    fn try_match_local_hook_decl(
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

    fn infer_local_init_kind(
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

    fn try_match_symbolic_preamble_alias(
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
                    env: Box::new(env.clone()),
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
                    env: Box::new(env.clone()),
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
                    env: Box::new(env.clone()),
                },
            ));
        }
        None
    }

    fn emit_bound_value(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        bv: &BoundValue,
    ) -> Result<(), String> {
        match bv {
            BoundValue::ModelPath { steps, .. } => {
                // Record Domain 0 read path if purely static field prefix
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

                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                Self::emit_model_access_steps(b, steps)?;
            }
            BoundValue::UnitArg { arg_idx, .. } => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::GetArg(*arg_idx));
            }
            BoundValue::SharedArrayElem { src_arg, idx_arg } => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::GetArg(*src_arg));
                b.emit(Instruction::GetArg(*idx_arg));
                b.emit(Instruction::GetArrayEl);
            }
            BoundValue::BuilderLocal {
                mount_loc,
                patch_loc,
                ..
            } => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::GetLocal(if is_patch {
                    *patch_loc
                } else {
                    *mount_loc
                }));
            }
            BoundValue::PreambleLocal {
                owner_unit_id,
                mount_loc,
                patch_loc,
                relay_bundle_loc,
                deps_d0,
                ..
            } => {
                let current_uid = unit.unit_id;
                if current_uid != *owner_unit_id {
                    unit.read_paths_d0.extend(deps_d0.iter().cloned());
                }
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                if current_uid == *owner_unit_id {
                    b.emit(Instruction::GetLocal(if is_patch {
                        *patch_loc
                    } else {
                        *mount_loc
                    }));
                } else {
                    let rcv =
                        b.capture_parent_local(*relay_bundle_loc, "__pui_ploc", false, false)?;
                    b.emit(Instruction::GetVarRef(rcv));
                }
            }
            BoundValue::ValSlot { val_off } => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                let vb = if is_patch { unit.p_vb } else { unit.m_vb };
                Self::emit_read_vals_slot(b, self.k.vals, vb, *val_off)?;
            }
            BoundValue::FoundLinearElem {
                owner_unit_id,
                mount_idx_loc,
                patch_idx_loc,
                relay_idx_bundle_loc,
                deps_d0,
                ..
            } => {
                let current_uid = unit.unit_id;
                if current_uid != *owner_unit_id {
                    unit.read_paths_d0.extend(deps_d0.iter().cloned());
                }
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                if current_uid == *owner_unit_id {
                    b.emit(Instruction::GetLocal(if is_patch {
                        *patch_idx_loc
                    } else {
                        *mount_idx_loc
                    }));
                } else {
                    let rcv = b.capture_parent_local(
                        *relay_idx_bundle_loc,
                        "__pui_find_idx",
                        false,
                        false,
                    )?;
                    b.emit(Instruction::GetVarRef(rcv));
                }
                let not_found = b.new_label();
                let done = b.new_label();
                b.push_i32(0);
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfTrue, not_found);
                b.push_bool(true);
                b.emit_jump(JumpOp::Goto, done);
                b.bind_label(not_found)?;
                b.emit(Instruction::Undefined);
                b.bind_label(done)?;
            }
            BoundValue::ConstNum(n) => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_f64(*n)?;
            }
            BoundValue::ConstBool(v) => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_bool(*v);
            }
            BoundValue::ConstStr(s) => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_str(s)?;
            }
            BoundValue::ConstUndefined => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::Undefined);
            }
            BoundValue::LocalRecord { .. }
            | BoundValue::PropsObject(_)
            | BoundValue::SlotTemplate(_)
            | BoundValue::CallbackArrow { .. }
            | BoundValue::HandlerLocal(_) => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_bool(true);
            }
            BoundValue::CallerExpr {
                mod_id,
                fn_id,
                range,
                env,
            } => {
                let mut cenv = (**env).clone();
                self.emit_expr_slice(unit, is_patch, *mod_id, *fn_id, range.clone(), &mut cenv)?;
            }
        }
        Ok(())
    }

    fn emit_model_access_steps(
        b: &mut StackFnBuilder,
        steps: &[ModelAccessStep],
    ) -> Result<(), String> {
        b.emit(Instruction::GetArg(0));
        for (i, st) in steps.iter().enumerate() {
            match st {
                ModelAccessStep::Field(f) => b.get_field(f)?,
                ModelAccessStep::ArrayIndexArg { arg_idx: a, .. } => {
                    b.emit(Instruction::GetArg(*a));
                    b.emit(Instruction::GetArrayEl);
                }
                ModelAccessStep::ArrayLast => {
                    // Re-emit `<entries>` rather than `Dup` so `perceus.rs` sees a clean linear
                    // `GetArrayEl` borrow chain without `Mov` on `STATE_BORROWED_TREE`!
                    Self::emit_model_access_steps(b, &steps[..i])?;
                    b.get_field("length")?;
                    b.push_i32(1);
                    b.emit(Instruction::Sub);
                    b.emit(Instruction::GetArrayEl);
                }
            }
        }
        Ok(())
    }

    fn emit_inline_arrow_expr(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        arrow_fn_id: FunctionId,
        arg_bvs: &[BoundValue],
        outer_env: &ViewEnv,
    ) -> Result<(), String> {
        let mut sub_env = self.derive_child_closure_env(mod_id, arrow_fn_id, outer_env);
        for (i, bv) in arg_bvs.iter().enumerate() {
            sub_env.args.insert(i as u16, bv.clone());
        }
        self.bind_function_param_locals(mod_id, arrow_fn_id, &mut sub_env);
        let (p_end, ret_pos) = {
            let func = &self.prog.modules[mod_id].tree.functions[arrow_fn_id];
            let pe = func
                .ops
                .iter()
                .position(|s| matches!(s.op, IrOp::ParameterInitializationEnd))
                .map_or(0, |p| p + 1);
            let rp = func
                .ops
                .iter()
                .rposition(|s| matches!(s.op, IrOp::Bytecode(Instruction::Return)))
                .unwrap_or(func.ops.len());
            (pe, rp)
        };
        self.emit_expr_slice(
            unit,
            is_patch,
            mod_id,
            arrow_fn_id,
            p_end..ret_pos,
            &mut sub_env,
        )
    }

    /// Translate an arbitrary `FunctionIr::ops[range]` slice into `unit.mount` or `unit.patch`!
    fn emit_expr_slice(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        if range.is_empty() {
            return Ok(());
        }

        // Pre-allocate jump target labels for internal jumps inside `range`
        let mut op_labels = BTreeMap::new();
        {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            for idx in range.clone() {
                if let IrOp::Bytecode(
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
                ) = ops[idx].op
                {
                    let tu = t as usize;
                    if tu >= range.start && tu <= range.end && !op_labels.contains_key(&tu) {
                        let lbl = if is_patch {
                            unit.patch.new_label()
                        } else {
                            unit.mount.new_label()
                        };
                        op_labels.insert(tu, lbl);
                    }
                }
            }
        }

        let mut i = range.start;
        while i < range.end {
            if let Some(&lbl) = op_labels.get(&i) {
                if is_patch {
                    unit.patch.bind_label(lbl)?;
                } else {
                    unit.mount.bind_label(lbl)?;
                }
            }

            // 1. Check for `D19` borrow-only array combinators (`count`, `sum`, `some`, `every`,
            //    `includes`, `indexOf`, `find`, `findIndex`, `reduce`, `min`, `max`) with inline arrow!
            if let Some(next_i) = self
                .try_emit_inline_borrow_array_op(unit, is_patch, mod_id, fn_id, i, range.end, env)?
            {
                i = next_i;
                continue;
            }

            // 2. Check for `props.key(arg0, ...)` pure callback prop invocation (e.g. `VirtualList` forwarding `props.key`)!
            if let Some(next_i) =
                self.try_emit_props_callback_call(unit, is_patch, mod_id, fn_id, i, range.end, env)?
            {
                i = next_i;
                continue;
            }

            // 3. Check for `m.field`, `local.field`, or `props.field` read (`<base_1op>; GetField(kc)[; GetField(kc2)...]`)!
            if let Some(next_i) = self.try_emit_special_field_read(
                unit, is_patch, mod_id, fn_id, i, range.end, env, &op_labels,
            )? {
                i = next_i;
                continue;
            }

            // 3. Check for color string literal in `style={{ bgColor: "#..." }}`? Handled when constant string is `#RRGGBB`?
            // Note: `StyleProps` in TS types colors as numbers; if someone wrote `"#112233"` in `DefineField`, keep string unless color prop.

            self.emit_single_ir_op(unit, is_patch, mod_id, fn_id, i, env, &op_labels)?;
            i += 1;
        }

        if let Some(&lbl) = op_labels.get(&range.end) {
            if is_patch {
                unit.patch.bind_label(lbl)?;
            } else {
                unit.mount.bind_label(lbl)?;
            }
        }
        Ok(())
    }

    fn try_emit_props_callback_call(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        env: &mut ViewEnv,
    ) -> Result<Option<usize>, String> {
        if cursor + 2 >= limit {
            return Ok(None);
        }
        let matched = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op else {
                return Ok(None);
            };
            let Some(pname) = ir_const_string(func, kc) else {
                return Ok(None);
            };
            let Some(BoundValue::PropsObject(pmap)) =
                self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), env)
            else {
                return Ok(None);
            };
            let (cb_mod, cb_fn, cb_env) = match pmap.get(&pname).cloned() {
                Some(BoundValue::CallbackArrow {
                    mod_id: cm,
                    arrow_fn_id: cf,
                    env: ce,
                }) => (cm, cf, ce),
                Some(BoundValue::SlotTemplate(SlotPayload::RenderArrow {
                    mod_id: cm,
                    arrow_fn_id: cf,
                    env: ce,
                })) => (cm, cf, ce),
                _ => return Ok(None),
            };
            let mut found = None;
            for cand in (cursor + 2)..limit {
                if let IrOp::Bytecode(Instruction::CallMethod(ac_u16)) = ops[cand].op
                    && let Some(slices) =
                        split_balanced_arg_slices(ops, (cursor + 2)..cand, usize::from(ac_u16))
                {
                    found = Some((cand + 1, cb_mod, cb_fn, cb_env, slices));
                    break;
                }
            }
            found
        };
        let Some((end_pc, cb_mod, cb_fn, cb_env, arg_slices)) = matched else {
            return Ok(None);
        };
        let mut arg_bvs = Vec::with_capacity(arg_slices.len());
        for ar in arg_slices {
            let bv = self
                .resolve_bound_value_of_slice(mod_id, fn_id, ar.clone(), env)
                .unwrap_or_else(|| BoundValue::CallerExpr {
                    mod_id,
                    fn_id,
                    range: ar,
                    env: Box::new(env.clone()),
                });
            arg_bvs.push(bv);
        }
        self.emit_inline_arrow_expr(unit, is_patch, cb_mod, cb_fn, &arg_bvs, &cb_env)?;
        Ok(Some(end_pc))
    }

    fn try_emit_special_field_read(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        env: &mut ViewEnv,
        op_labels: &BTreeMap<usize, crate::engine::compiler::ui::emitter::LabelId>,
    ) -> Result<Option<usize>, String> {
        if cursor + 1 >= limit || op_labels.contains_key(&(cursor + 1)) {
            return Ok(None);
        }

        // First check optional-chaining `foundElem?.f0[.f1...]` on `BoundValue::FoundLinearElem`!
        let opt_chain_found = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if let Some(BoundValue::FoundLinearElem {
                mod_id: fm,
                fn_id: ff,
                arr_range,
                env: fenv,
                owner_unit_id,
                mount_idx_loc,
                patch_idx_loc,
                relay_idx_bundle_loc,
                deps_d0,
            }) = self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), env)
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
                let mut fields = Vec::new();
                let mut p = target;
                let mut all_fields = true;
                while p < opt_end {
                    match ops[p].op {
                        IrOp::UiMark(_) => p += 1,
                        IrOp::Bytecode(Instruction::GetField(kc)) => {
                            if let Some(fnm) = ir_const_string(func, kc) {
                                fields.push(fnm);
                                p += 1;
                            } else {
                                all_fields = false;
                                break;
                            }
                        }
                        _ => {
                            all_fields = false;
                            break;
                        }
                    }
                }
                if all_fields && !fields.is_empty() {
                    Some((
                        opt_end,
                        fm,
                        ff,
                        arr_range,
                        fenv,
                        owner_unit_id,
                        mount_idx_loc,
                        patch_idx_loc,
                        relay_idx_bundle_loc,
                        deps_d0,
                        fields,
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((
            opt_end,
            fm,
            ff,
            arr_range,
            fenv,
            owner_unit_id,
            mount_idx_loc,
            patch_idx_loc,
            relay_idx_bundle_loc,
            deps_d0,
            fields,
        )) = opt_chain_found
        {
            self.emit_found_linear_elem_fields(
                unit,
                is_patch,
                fm,
                ff,
                arr_range,
                &fenv,
                owner_unit_id,
                mount_idx_loc,
                patch_idx_loc,
                relay_idx_bundle_loc,
                &deps_d0,
                &fields,
            )?;
            return Ok(Some(opt_end));
        }

        let (base_bv, fname) = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            let IrOp::Bytecode(Instruction::GetField(kc)) = func.ops[cursor + 1].op else {
                return Ok(None);
            };
            let Some(fnm) = ir_const_string(func, kc) else {
                return Ok(None);
            };
            let Some(bbv) =
                self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), env)
            else {
                return Ok(None);
            };
            (bbv, fnm)
        };

        match base_bv {
            BoundValue::FoundLinearElem {
                mod_id: fm,
                fn_id: ff,
                arr_range,
                env: fenv,
                owner_unit_id,
                mount_idx_loc,
                patch_idx_loc,
                relay_idx_bundle_loc,
                deps_d0,
            } => {
                // Consume consecutive `.f0.f1...` fields
                let mut fields = vec![fname];
                let mut next_pc = cursor + 2;
                {
                    let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                    while next_pc < limit {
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
                self.emit_found_linear_elem_fields(
                    unit,
                    is_patch,
                    fm,
                    ff,
                    arr_range,
                    &fenv,
                    owner_unit_id,
                    mount_idx_loc,
                    patch_idx_loc,
                    relay_idx_bundle_loc,
                    &deps_d0,
                    &fields,
                )?;
                Ok(Some(next_pc))
            }
            BoundValue::PropsObject(pmap) => {
                let val_bv = pmap
                    .get(&fname)
                    .cloned()
                    .unwrap_or(BoundValue::ConstUndefined);
                self.emit_bound_value(unit, is_patch, &val_bv)?;
                Ok(Some(cursor + 2))
            }
            BoundValue::LocalRecord { fields } => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                match fields.get(&fname) {
                    Some(LocalFieldSlot::Num { off, is_bool }) => {
                        let lnb = if is_patch { unit.p_lnb } else { unit.m_lnb };
                        let ln_cv =
                            b.capture_parent_local(self.k.loc_nums, "__pui_LOC_NUMS", true, false)?;
                        b.emit(Instruction::GetVarRef(ln_cv));
                        b.emit(Instruction::GetLocal(lnb));
                        if *off > 0 {
                            b.push_i32(*off as i32);
                            b.emit(Instruction::Add);
                        }
                        b.emit(Instruction::GetArrayEl);
                        if *is_bool {
                            b.push_i32(0);
                            b.emit(Instruction::StrictNeq);
                        }
                    }
                    Some(LocalFieldSlot::Str { off }) => {
                        let lsb = if is_patch { unit.p_lsb } else { unit.m_lsb };
                        let ls_cv =
                            b.capture_parent_local(self.k.loc_strs, "__pui_LOC_STRS", true, true)?;
                        b.emit(Instruction::GetVarRef(ls_cv));
                        b.emit(Instruction::GetLocal(lsb));
                        if *off > 0 {
                            b.push_i32(*off as i32);
                            b.emit(Instruction::Add);
                        }
                        b.emit(Instruction::GetArrayEl);
                    }
                    Some(LocalFieldSlot::Val { off }) => {
                        let vb = if is_patch { unit.p_vb } else { unit.m_vb };
                        Self::emit_read_vals_slot(b, self.k.vals, vb, *off)?;
                    }
                    None => b.emit(Instruction::Undefined),
                }
                Ok(Some(cursor + 2))
            }
            BoundValue::ModelPath {
                mut steps, mut ty, ..
            } => {
                // Greedily consume consecutive `.f0.f1...` `GetField` instructions so `m.selectedId`
                // records `ModelPath::Field(["selectedId"])` (or `m.rows.length` records
                // `ModelPath::ArrayStructure(["rows"])`) instead of falsely marking the root `ModelPath::Field([])`!
                let mut fields = vec![fname];
                let mut next_pc = cursor + 2;
                {
                    let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                    while next_pc < limit && !op_labels.contains_key(&next_pc) {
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
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        Self::emit_model_access_steps(b, &steps)?;
                        b.get_field("length")?;
                        return Ok(Some(next_pc));
                    }
                    ty = ty.and_then(|t| self.layout.resolve_single_field(&t, f));
                    steps.push(ModelAccessStep::Field(f.clone()));
                }

                let ext_bv = BoundValue::ModelPath {
                    steps,
                    ty,
                    key_field: None,
                };
                self.emit_bound_value(unit, is_patch, &ext_bv)?;
                Ok(Some(next_pc))
            }
            _ => Ok(None),
        }
    }

    fn emit_found_linear_elem_fields(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        arr_mod: ModuleId,
        arr_fn: FunctionId,
        arr_range: Range<usize>,
        arr_env: &ViewEnv,
        owner_unit_id: usize,
        mount_idx_loc: u16,
        patch_idx_loc: u16,
        relay_idx_bundle_loc: u16,
        deps_d0: &BTreeSet<ModelPath>,
        fields: &[String],
    ) -> Result<(), String> {
        let current_uid = unit.unit_id;
        if current_uid != owner_unit_id {
            unit.read_paths_d0.extend(deps_d0.iter().cloned());
        }
        let (idx_tmp, not_found, done) = {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let it = b.alloc_local(None, false, false, TsTypeHint::Number)?;
            if current_uid == owner_unit_id {
                b.emit(Instruction::GetLocal(if is_patch {
                    patch_idx_loc
                } else {
                    mount_idx_loc
                }));
            } else {
                let rcv =
                    b.capture_parent_local(relay_idx_bundle_loc, "__pui_find_idx", false, false)?;
                b.emit(Instruction::GetVarRef(rcv));
            }
            b.emit(Instruction::SetLocal(it));
            let nf = b.new_label();
            let dn = b.new_label();
            b.push_i32(0);
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfTrue, nf);
            (it, nf, dn)
        };
        let mut cenv = arr_env.clone();
        self.emit_expr_slice(unit, is_patch, arr_mod, arr_fn, arr_range, &mut cenv)?;
        let b = if is_patch {
            &mut unit.patch
        } else {
            &mut unit.mount
        };
        b.emit(Instruction::GetLocal(idx_tmp));
        b.emit(Instruction::GetArrayEl);
        for f in fields {
            b.get_field(f)?;
        }
        b.emit_jump(JumpOp::Goto, done);
        b.bind_label(not_found)?;
        b.emit(Instruction::Undefined);
        b.bind_label(done)?;
        Ok(())
    }

    /// Inline `D19` borrow-only array functions (`count`, `sum`, `some`, `every`, `includes`, `indexOf`,
    /// `find`, `findIndex`, `reduce`, `min`, `max`) directly into a zero-closure `0..arr.length` loop!
    fn try_emit_inline_borrow_array_op(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        env: &mut ViewEnv,
    ) -> Result<Option<usize>, String> {
        self.try_emit_inline_borrow_array_op_inner(
            unit, is_patch, mod_id, fn_id, cursor, limit, env, None,
        )
    }

    fn try_emit_inline_borrow_array_op_inner(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        env: &mut ViewEnv,
        override_ik: Option<IntrinsicKind>,
    ) -> Result<Option<usize>, String> {
        let ik = {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                ops[cursor].op
            else {
                return Ok(None);
            };
            let Some(ResolvedSymbol::Intrinsic(raw_ik)) =
                self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
            else {
                return Ok(None);
            };
            if !raw_ik.is_borrow_array_fn() || raw_ik == IntrinsicKind::Select {
                return Ok(None);
            }
            override_ik.unwrap_or(raw_ik)
        };

        let (call_pc, argc, arg_slices) = {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            let mut found = None;
            for cand in (cursor + 2)..limit {
                if let IrOp::Bytecode(Instruction::Call(ac_u16)) = ops[cand].op {
                    let ac = usize::from(ac_u16);
                    if (1..=3).contains(&ac)
                        && let Some(slices) = split_balanced_arg_slices(ops, (cursor + 1)..cand, ac)
                    {
                        found = Some((cand, ac, slices));
                        break;
                    }
                }
            }
            let Some(f) = found else {
                return Ok(None);
            };
            f
        };

        // Check optional inline arrow `(it, idx) => ...` on arg 1
        let arrow_fid_opt = if argc >= 2 {
            let r1 = self.trim_ir_range(mod_id, fn_id, arg_slices[1].clone());
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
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

        // Only inline when either 1-arg (`count(arr)`, `sum(arr)`, `min(arr)`, `max(arr)`),
        // value-arg (`includes(arr, val)`, `indexOf(arr, val)`), or inline arrow!
        let is_value_op = matches!(ik, IntrinsicKind::Includes | IntrinsicKind::IndexOf);
        if argc >= 2 && !is_value_op && arrow_fid_opt.is_none() {
            return Ok(None);
        }

        // Record `ArrayElements` read path if `arg_slices[0]` is a linear `ModelPath`
        let arr_bv = self.resolve_bound_value_of_slice(mod_id, fn_id, arg_slices[0].clone(), env);
        let elem_ty_opt = if let Some(BoundValue::ModelPath { steps, ty, .. }) = &arr_bv {
            if steps.iter().all(|s| matches!(s, ModelAccessStep::Field(_))) {
                let chain: Vec<String> = steps
                    .iter()
                    .filter_map(|s| match s {
                        ModelAccessStep::Field(f) => Some(f.clone()),
                        _ => None,
                    })
                    .collect();
                unit.read_paths_d0.insert(ModelPath::ArrayElements(chain));
            }
            match ty {
                Some(ModelType::Array(inner)) => Some((**inner).clone()),
                _ => None,
            }
        } else {
            None
        };
        let _ = elem_ty_opt;

        // Allocate loop locals (`i`, `n`, `acc`, optional `needle`)
        let (i_loc, n_loc, acc_loc) = {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            (
                b.alloc_local(None, false, false, TsTypeHint::Number)?,
                b.alloc_local(None, false, false, TsTypeHint::Number)?,
                b.alloc_local(None, false, false, TsTypeHint::Unknown)?,
            )
        };

        // Compute `n_loc = arr.length` without storing linear `arr` in a local!
        self.emit_expr_slice(unit, is_patch, mod_id, fn_id, arg_slices[0].clone(), env)?;
        {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.get_field("length")?;
            b.emit(Instruction::PutLocal(n_loc));
            b.push_i32(0);
            b.emit(Instruction::PutLocal(i_loc));
        }

        let needle_loc = if is_value_op && argc >= 2 {
            let nl = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Unknown)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Unknown)?
            };
            self.emit_expr_slice(unit, is_patch, mod_id, fn_id, arg_slices[1].clone(), env)?;
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.emit(Instruction::PutLocal(nl));
            Some(nl)
        } else {
            None
        };

        // Initialize `acc_loc`
        if ik == IntrinsicKind::Reduce && argc >= 3 {
            self.emit_expr_slice(unit, is_patch, mod_id, fn_id, arg_slices[2].clone(), env)?;
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.emit(Instruction::PutLocal(acc_loc));
        } else {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            match ik {
                IntrinsicKind::Count | IntrinsicKind::Sum => b.push_i32(0),
                IntrinsicKind::Some | IntrinsicKind::Includes => b.push_bool(false),
                IntrinsicKind::Every => b.push_bool(true),
                IntrinsicKind::IndexOf | IntrinsicKind::FindIndex => b.push_i32(-1),
                IntrinsicKind::Find
                | IntrinsicKind::Min
                | IntrinsicKind::Max
                | IntrinsicKind::Reduce => {
                    b.emit(Instruction::Undefined);
                }
                _ => b.emit(Instruction::Undefined),
            }
            b.emit(Instruction::PutLocal(acc_loc));
        }

        // Fast O(1) `count(arr)` with no predicate -> `n_loc`!
        if ik == IntrinsicKind::Count && argc == 1 {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.emit(Instruction::GetLocal(n_loc));
            return Ok(Some(call_pc + 1));
        }

        let (loop_top, loop_end) = {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let t = b.new_label();
            let e = b.new_label();
            b.bind_label(t)?;
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetLocal(n_loc));
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfFalse, e);
            (t, e)
        };

        // Construct a symbolic `BoundValue` for `arr[i_loc]` that re-reads `arr[i_loc]` in place
        // (borrowing cleanly without storing a linear element struct in a local unless `Find` returns a scalar/Shared!)
        // Wait: inside the inline arrow `(it, idx) => it.active`, `it` is only read via `it.<field>`!
        // Look how clean a `ModelPath` or inline `arr[i]` is: if we evaluate `arr[i_loc]` via a `BoundValue`!
        let idx_bv = BoundValue::BuilderLocal {
            mount_loc: if is_patch { 0 } else { i_loc },
            patch_loc: if is_patch { i_loc } else { 0 },
            is_string: false,
        };

        // Helper closure emitting `arr[i_loc]` directly onto stack
        let arr_slice = arg_slices[0].clone();
        if is_value_op {
            self.emit_expr_slice(unit, is_patch, mod_id, fn_id, arr_slice, env)?;
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.emit(Instruction::GetLocal(i_loc));
            b.emit(Instruction::GetArrayEl);
            b.emit(Instruction::GetLocal(needle_loc.expect("is_value_op")));
            b.emit(Instruction::StrictEq);
            let no_hit = b.new_label();
            b.emit_jump(JumpOp::IfFalse, no_hit);
            if ik == IntrinsicKind::Includes {
                b.push_bool(true);
            } else {
                b.emit(Instruction::GetLocal(i_loc));
            }
            b.emit(Instruction::PutLocal(acc_loc));
            b.emit_jump(JumpOp::Goto, loop_end);
            b.bind_label(no_hit)?;
        } else {
            // Evaluate inline arrow or element value!
            let val_loc = if is_patch {
                unit.patch
                    .alloc_local(None, false, false, TsTypeHint::Unknown)?
            } else {
                unit.mount
                    .alloc_local(None, false, false, TsTypeHint::Unknown)?
            };
            if let Some(afid) = arrow_fid_opt {
                // Bind `it` inside `afid` to a synthetic expression `arr_slice[i_loc]`!
                let elem_bv = self.build_array_elem_local_read_bv(
                    mod_id,
                    fn_id,
                    arr_slice.clone(),
                    i_loc,
                    is_patch,
                    env,
                )?;
                if ik == IntrinsicKind::Reduce {
                    let acc_bv = BoundValue::BuilderLocal {
                        mount_loc: if is_patch { 0 } else { acc_loc },
                        patch_loc: if is_patch { acc_loc } else { 0 },
                        is_string: false,
                    };
                    self.emit_inline_arrow_expr(
                        unit,
                        is_patch,
                        mod_id,
                        afid,
                        &[acc_bv, elem_bv, idx_bv],
                        env,
                    )?;
                } else {
                    self.emit_inline_arrow_expr(
                        unit,
                        is_patch,
                        mod_id,
                        afid,
                        &[elem_bv, idx_bv],
                        env,
                    )?;
                }
            } else {
                self.emit_expr_slice(unit, is_patch, mod_id, fn_id, arr_slice.clone(), env)?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetArrayEl);
            }
            {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::PutLocal(val_loc));
            }

            match ik {
                IntrinsicKind::Count => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let sk = b.new_label();
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit_jump(JumpOp::IfFalse, sk);
                    b.emit(Instruction::GetLocal(acc_loc));
                    b.push_i32(1);
                    b.emit(Instruction::Add);
                    b.emit(Instruction::PutLocal(acc_loc));
                    b.bind_label(sk)?;
                }
                IntrinsicKind::Sum => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::GetLocal(acc_loc));
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit(Instruction::Add);
                    b.emit(Instruction::PutLocal(acc_loc));
                }
                IntrinsicKind::Some => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let sk = b.new_label();
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit_jump(JumpOp::IfFalse, sk);
                    b.push_bool(true);
                    b.emit(Instruction::PutLocal(acc_loc));
                    b.emit_jump(JumpOp::Goto, loop_end);
                    b.bind_label(sk)?;
                }
                IntrinsicKind::Every => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let sk = b.new_label();
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit_jump(JumpOp::IfTrue, sk);
                    b.push_bool(false);
                    b.emit(Instruction::PutLocal(acc_loc));
                    b.emit_jump(JumpOp::Goto, loop_end);
                    b.bind_label(sk)?;
                }
                IntrinsicKind::FindIndex => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let sk = b.new_label();
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit_jump(JumpOp::IfFalse, sk);
                    b.emit(Instruction::GetLocal(i_loc));
                    b.emit(Instruction::PutLocal(acc_loc));
                    b.emit_jump(JumpOp::Goto, loop_end);
                    b.bind_label(sk)?;
                }
                IntrinsicKind::Find => {
                    let hit = if is_patch {
                        unit.patch.new_label()
                    } else {
                        unit.mount.new_label()
                    };
                    let sk = if is_patch {
                        unit.patch.new_label()
                    } else {
                        unit.mount.new_label()
                    };
                    {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::GetLocal(val_loc));
                        b.emit_jump(JumpOp::IfTrue, hit);
                        b.emit_jump(JumpOp::Goto, sk);
                        b.bind_label(hit)?;
                    }
                    self.emit_expr_slice(unit, is_patch, mod_id, fn_id, arr_slice, env)?;
                    {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::GetLocal(i_loc));
                        b.emit(Instruction::GetArrayEl);
                        b.emit(Instruction::PutLocal(acc_loc));
                        b.emit_jump(JumpOp::Goto, loop_end);
                        b.bind_label(sk)?;
                    }
                }
                IntrinsicKind::Min | IntrinsicKind::Max => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let take = b.new_label();
                    let sk = b.new_label();
                    b.emit(Instruction::GetLocal(acc_loc));
                    b.emit(Instruction::Undefined);
                    b.emit(Instruction::StrictEq);
                    b.emit_jump(JumpOp::IfTrue, take);
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit(Instruction::GetLocal(acc_loc));
                    b.emit(if ik == IntrinsicKind::Min {
                        Instruction::Lt
                    } else {
                        Instruction::Gt
                    });
                    b.emit_jump(JumpOp::IfFalse, sk);
                    b.bind_label(take)?;
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit(Instruction::PutLocal(acc_loc));
                    b.bind_label(sk)?;
                }
                IntrinsicKind::Reduce => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::GetLocal(val_loc));
                    b.emit(Instruction::PutLocal(acc_loc));
                }
                _ => {}
            }
        }

        {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            b.emit(Instruction::GetLocal(i_loc));
            b.push_i32(1);
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(i_loc));
            b.emit_jump(JumpOp::Goto, loop_top);
            b.bind_label(loop_end)?;
            b.emit(Instruction::GetLocal(acc_loc));
        }

        Ok(Some(call_pc + 1))
    }

    fn build_array_elem_local_read_bv(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        arr_slice: Range<usize>,
        idx_builder_local: u16,
        is_patch: bool,
        env: &ViewEnv,
    ) -> Result<BoundValue, String> {
        // Synthesize a tiny 3-op synthetic function slice `[arr_slice..., GetLocal(syn_i), GetArrayEl]`
        // on `prog.modules[mod_id].tree.functions[fn_id]` (appended after end of `ops` — unreachable from `fn_id`,
        // purely used as a clean `CallerExpr` slice!)
        let syn_i_ir_loc = {
            let tree = &mut self.prog.modules[mod_id].tree;
            let tmp_nid = tree.names.intern("__pui_tmp");
            let func = &mut tree.functions[fn_id];
            let l = u16::try_from(func.locals.len()).map_err(|_| "IR local overflow".to_owned())?;
            func.locals.push(tmp_nid);
            let start = func.ops.len();
            for p in arr_slice {
                let op_copy =
                    crate::engine::compiler::ui::emitter::clone_spanned_ir_op(&func.ops[p]);
                func.ops.push(op_copy);
            }
            func.ops
                .push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(l)),
                    pc_site: None,
                });
            func.ops
                .push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArrayEl),
                    pc_site: None,
                });
            let end = func.ops.len();
            (l, start..end)
        };
        let mut nenv = env.clone();
        nenv.locals.insert(
            syn_i_ir_loc.0,
            BoundValue::BuilderLocal {
                mount_loc: if is_patch { 0 } else { idx_builder_local },
                patch_loc: if is_patch { idx_builder_local } else { 0 },
                is_string: false,
            },
        );
        Ok(BoundValue::CallerExpr {
            mod_id,
            fn_id,
            range: syn_i_ir_loc.1,
            env: Box::new(nenv),
        })
    }

    /// Translate ONE `SpannedIrOp` at `op_idx` inside `(mod_id, fn_id)` into `unit.mount` or `unit.patch`.
    fn emit_single_ir_op(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        fn_id: FunctionId,
        op_idx: usize,
        env: &mut ViewEnv,
        op_labels: &BTreeMap<usize, crate::engine::compiler::ui::emitter::LabelId>,
    ) -> Result<(), String> {
        let op_clone = crate::engine::compiler::ui::emitter::clone_spanned_ir_op(
            &self.prog.modules[mod_id].tree.functions[fn_id].ops[op_idx],
        )
        .op;

        match op_clone {
            IrOp::UiMark(_)
            | IrOp::EnterScope(_)
            | IrOp::PrepareCatchScope(_)
            | IrOp::LeaveScope(_)
            | IrOp::ParameterInitializationEnd => {}

            IrOp::PushConstant(c) => {
                enum ConstPrim {
                    Str(String),
                    F64(f64),
                    I32(i32),
                    Undef,
                }
                let cp =
                    match &self.prog.modules[mod_id].tree.functions[fn_id].constants[c as usize] {
                        IrConstant::Primitive(PrimitiveValue::String(s))
                        | IrConstant::AtomString(s) => ConstPrim::Str(s.to_utf8_lossy()),
                        IrConstant::Primitive(PrimitiveValue::Float(f)) => ConstPrim::F64(*f),
                        IrConstant::Primitive(PrimitiveValue::Int(n)) => ConstPrim::I32(*n),
                        _ => ConstPrim::Undef,
                    };
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                match cp {
                    ConstPrim::Str(txt) => b.push_str(&txt)?,
                    ConstPrim::F64(f) => b.push_f64(f)?,
                    ConstPrim::I32(n) => b.push_i32(n),
                    ConstPrim::Undef => b.emit(Instruction::Undefined),
                }
            }

            IrOp::TemplateCall {
                argument_count,
                method: _,
            } => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::CallMethod(argument_count as u16));
            }

            IrOp::MakeClosure(c_idx) => {
                // Non-inlined closure (e.g. inside `select(arr, { sortBy: (it) => it.score })`):
                // compile the child function into a standalone `StackFnBuilder` or lower via `lower_ui_module_tree`?
                let cfid = match self.prog.modules[mod_id].tree.functions[fn_id]
                    .constants
                    .get(c_idx as usize)
                {
                    Some(IrConstant::Child(fid)) => Some(*fid),
                    _ => None,
                };
                if let Some(child_fid) = cfid {
                    let (h_name, h_loc) =
                        self.compile_plain_helper_closure(unit, is_patch, mod_id, child_fid, env)?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let h_cv = b.capture_parent_local(h_loc, &h_name, false, false)?;
                    b.emit(Instruction::GetVarRef(h_cv));
                } else {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::Undefined);
                }
            }

            IrOp::Bytecode(insn) => match insn {
                Instruction::GetArg(a) => {
                    if let Some(bv) = env.args.get(&a).cloned() {
                        self.emit_bound_value(unit, is_patch, &bv)?;
                    } else {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::Undefined);
                    }
                }
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                    if let Some(bv) = env.locals.get(&l).cloned() {
                        self.emit_bound_value(unit, is_patch, &bv)?;
                    } else {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::Undefined);
                    }
                }
                Instruction::PutLocal(l)
                | Instruction::PutLocalCheck(l)
                | Instruction::InitializeLocal(l) => {
                    let (m_loc, p_loc, val_off, relay_loc) =
                        self.ensure_preamble_local_slot(unit, l, env)?;
                    let vb = if is_patch { unit.p_vb } else { unit.m_vb };
                    let dst_loc = if is_patch { p_loc } else { m_loc };
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::PutLocal(dst_loc));
                    Self::emit_write_vals_slot(b, self.k.vals, vb, val_off, |b2| {
                        b2.emit(Instruction::GetLocal(dst_loc));
                        Ok(())
                    })?;
                    let rcv = b.capture_parent_local(relay_loc, "__pui_ploc", false, false)?;
                    b.emit(Instruction::GetLocal(dst_loc));
                    b.emit(Instruction::PutVarRef(rcv));
                }
                Instruction::SetLocal(l) | Instruction::SetLocalCheck(l) => {
                    let (m_loc, p_loc, val_off, relay_loc) =
                        self.ensure_preamble_local_slot(unit, l, env)?;
                    let vb = if is_patch { unit.p_vb } else { unit.m_vb };
                    let dst_loc = if is_patch { p_loc } else { m_loc };
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::PutLocal(dst_loc));
                    Self::emit_write_vals_slot(b, self.k.vals, vb, val_off, |b2| {
                        b2.emit(Instruction::GetLocal(dst_loc));
                        Ok(())
                    })?;
                    let rcv = b.capture_parent_local(relay_loc, "__pui_ploc", false, false)?;
                    b.emit(Instruction::GetLocal(dst_loc));
                    b.emit(Instruction::PutVarRef(rcv));
                    b.emit(Instruction::GetLocal(dst_loc));
                }
                Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_) => {}

                Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv) => {
                    if let Some(ResolvedSymbol::Buffer(bidx)) =
                        self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
                    {
                        unit.read_paths_d0.insert(ModelPath::Buffer(bidx as u16));
                    }
                    if let Some(bv) = env.closures.get(&cv).cloned() {
                        self.emit_bound_value(unit, is_patch, &bv)?;
                    } else if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
                        if let Some(ResolvedSymbol::Buffer(bidx)) =
                            self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
                        {
                            unit.read_paths_d0
                                .insert(ModelPath::Buffer(self.prog.buffers[bidx].buffer_id));
                        }
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let mapped_cv = b.capture_parent_local(b_loc, &b_name, is_lex, false)?;
                        b.emit(if is_lex {
                            Instruction::GetVarRefCheck(mapped_cv)
                        } else {
                            Instruction::GetVarRef(mapped_cv)
                        });
                    } else if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let mapped_g = b.capture_parent_global(g_cv, &gname)?;
                        b.emit(Instruction::GetVar(mapped_g));
                    } else {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::Undefined);
                    }
                }
                Instruction::GetVar(cv) | Instruction::GetVarUndef(cv) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let mapped_g = b.capture_parent_global(g_cv, &gname)?;
                        b.emit(if matches!(insn, Instruction::GetVarUndef(_)) {
                            Instruction::GetVarUndef(mapped_g)
                        } else {
                            Instruction::GetVar(mapped_g)
                        });
                    } else {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::Undefined);
                    }
                }

                Instruction::GetField(kc) => {
                    let fname =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                            .unwrap_or_default();
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.get_field(&fname)?;
                }
                Instruction::GetField2(kc) => {
                    let fname =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                            .unwrap_or_default();
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.get_field2(&fname)?;
                }
                Instruction::PutField(kc) => {
                    let fname =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                            .unwrap_or_default();
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.put_field(&fname)?;
                }
                Instruction::DefineField(kc) => {
                    let fname =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                            .unwrap_or_default();
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.define_field(&fname)?;
                }
                Instruction::PushConst(kc) => {
                    enum ConstPrim2 {
                        Str(String),
                        F64(f64),
                        I32(i32),
                        Undef,
                    }
                    let cp = match &self.prog.modules[mod_id].tree.functions[fn_id].constants
                        [kc as usize]
                    {
                        IrConstant::Primitive(PrimitiveValue::String(s))
                        | IrConstant::AtomString(s) => ConstPrim2::Str(s.to_utf8_lossy()),
                        IrConstant::Primitive(PrimitiveValue::Float(f)) => ConstPrim2::F64(*f),
                        IrConstant::Primitive(PrimitiveValue::Int(n)) => ConstPrim2::I32(*n),
                        _ => ConstPrim2::Undef,
                    };
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    match cp {
                        ConstPrim2::Str(txt) => b.push_str(&txt)?,
                        ConstPrim2::F64(f) => b.push_f64(f)?,
                        ConstPrim2::I32(n) => b.push_i32(n),
                        ConstPrim2::Undef => b.emit(Instruction::Undefined),
                    }
                }

                Instruction::IfFalse(t) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit_jump(JumpOp::IfFalse, lbl);
                    }
                }
                Instruction::IfTrue(t) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit_jump(JumpOp::IfTrue, lbl);
                    }
                }
                Instruction::Goto(t) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit_jump(JumpOp::Goto, lbl);
                    }
                }

                other => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(other);
                }
            },
            IrOp::UiJsx(_) => {
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.push_bool(true);
            }
            _ => {}
        }
        Ok(())
    }

    fn ensure_preamble_local_slot(
        &mut self,
        unit: &mut UnitBuilders,
        ir_loc: u16,
        env: &mut ViewEnv,
    ) -> Result<(u16, u16, usize, u16), String> {
        if let Some(BoundValue::PreambleLocal {
            owner_unit_id,
            mount_loc,
            patch_loc,
            val_off,
            relay_bundle_loc,
            ..
        }) = env.locals.get(&ir_loc)
            && *owner_unit_id == unit.unit_id
        {
            return Ok((*mount_loc, *patch_loc, *val_off, *relay_bundle_loc));
        }
        let ml = unit
            .mount
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let pl = unit
            .patch
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let val_off = unit.alloc_val_slot();
        let rname = format!("__pui_ploc_u{}_{ir_loc}", unit.unit_id);
        let relay_loc =
            self.linker
                .bundle
                .alloc_local(Some(&rname), false, false, TsTypeHint::Unknown)?;
        env.locals.insert(
            ir_loc,
            BoundValue::PreambleLocal {
                owner_unit_id: unit.unit_id,
                mount_loc: ml,
                patch_loc: pl,
                val_off,
                relay_bundle_loc: relay_loc,
                deps_d0: unit.read_paths_d0.clone(),
            },
        );
        Ok((ml, pl, val_off, relay_loc))
    }

    fn resolve_closure_to_bundle_local(
        &self,
        mod_id: ModuleId,
        mut fn_id: FunctionId,
        mut cv_idx: u16,
    ) -> Option<(u16, bool, String)> {
        let m = self.prog.modules.get(mod_id)?;
        while fn_id != 0 {
            let func = m.tree.functions.get(fn_id)?;
            let cv = func.closure_variables.get(usize::from(cv_idx))?;
            match cv.source {
                ClosureSource::ParentClosure(pcv) => {
                    fn_id = func.parent?.function;
                    cv_idx = pcv;
                }
                _ => return None,
            }
        }
        let root_fn = &m.tree.functions[0];
        let cv = root_fn.closure_variables.get(usize::from(cv_idx))?;
        if matches!(
            cv.source,
            ClosureSource::Global | ClosureSource::GlobalDeclaration
        ) {
            return None;
        }
        let key = m
            .closure_to_canonical_binding
            .get(&cv_idx)
            .copied()
            .unwrap_or((mod_id, usize::from(cv_idx)));
        let &(b_loc, is_lex) = self.links.canonical_locals.get(&key)?;
        let name = closure_name_string(root_fn, cv.name).unwrap_or_else(|| format!("b{b_loc}"));
        Some((b_loc, is_lex, name))
    }

    fn compile_plain_helper_closure(
        &mut self,
        unit: &mut UnitBuilders,
        is_patch: bool,
        mod_id: ModuleId,
        child_fid: FunctionId,
        outer_env: &ViewEnv,
    ) -> Result<(String, u16), String> {
        let fn_name = format!(
            "__pui_pclos_m{mod_id}_f{child_fid}_n{}",
            self.fn_inits.len()
        );
        let mut cb = StackFnBuilder::new(Some(&fn_name));
        let param_cnt = self.prog.modules[mod_id].tree.functions[child_fid]
            .parameters
            .len();
        for p in 0..param_cnt {
            cb.add_param(&format!("a{p}"), TsTypeHint::Unknown)?;
        }
        let mut sub_env = self.derive_child_closure_env(mod_id, child_fid, outer_env);
        for p in 0..param_cnt {
            sub_env.args.insert(
                p as u16,
                BoundValue::UnitArg {
                    arg_idx: p as u16,
                    is_string: false,
                },
            );
        }
        self.bind_function_param_locals(mod_id, child_fid, &mut sub_env);

        let ops_len = self.prog.modules[mod_id].tree.functions[child_fid]
            .ops
            .len();
        let mut op_labels = BTreeMap::new();
        {
            let ops = &self.prog.modules[mod_id].tree.functions[child_fid].ops;
            for sop in ops.iter().take(ops_len) {
                if let IrOp::Bytecode(
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
                ) = sop.op
                {
                    let tu = t as usize;
                    if tu <= ops_len && !op_labels.contains_key(&tu) {
                        op_labels.insert(tu, cb.new_label());
                    }
                }
            }
        }

        let mut local_slots: BTreeMap<u16, u16> = BTreeMap::new();
        let mut idx = 0usize;
        while idx < ops_len {
            if let Some(&lbl) = op_labels.get(&idx) {
                cb.bind_label(lbl)?;
            }
            let op_clone = crate::engine::compiler::ui::emitter::clone_spanned_ir_op(
                &self.prog.modules[mod_id].tree.functions[child_fid].ops[idx],
            )
            .op;
            match op_clone {
                IrOp::Bytecode(Instruction::GetArg(a)) => {
                    cb.emit(Instruction::GetArg(a));
                }
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    if let Some(BoundValue::UnitArg { arg_idx, .. }) = sub_env.locals.get(&l) {
                        cb.emit(Instruction::GetArg(*arg_idx));
                    } else if let Some(&sl) = local_slots.get(&l) {
                        cb.emit(Instruction::GetLocal(sl));
                    } else {
                        cb.emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(
                    Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l)
                    | Instruction::InitializeLocal(l),
                ) => {
                    let sl = if let Some(&s) = local_slots.get(&l) {
                        s
                    } else {
                        let s = cb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        local_slots.insert(l, s);
                        s
                    };
                    cb.emit(Instruction::PutLocal(sl));
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    match sub_env.closures.get(&cv) {
                        Some(BoundValue::ModelPath { steps, .. }) => {
                            let base_steps = steps.clone();
                            let mut field_chain = Vec::new();
                            let mut p = idx + 1;
                            while p < ops_len && !op_labels.contains_key(&p) {
                                let func = &self.prog.modules[mod_id].tree.functions[child_fid];
                                if let IrOp::Bytecode(Instruction::GetField(kc)) = func.ops[p].op
                                    && let Some(fnm) = ir_const_string(func, kc)
                                {
                                    field_chain.push(fnm);
                                    p += 1;
                                } else {
                                    break;
                                }
                            }
                            let mut full_steps = base_steps;
                            for f in field_chain {
                                full_steps.push(ModelAccessStep::Field(f));
                            }
                            let relay_name = format!("__pui_pclos_cap_{}", self.next_unit_id);
                            self.next_unit_id += 1;
                            let relay_loc = self.linker.bundle.alloc_local(
                                Some(&relay_name),
                                false,
                                false,
                                TsTypeHint::Unknown,
                            )?;
                            let path_bv = BoundValue::ModelPath {
                                steps: full_steps,
                                ty: None,
                                key_field: None,
                            };
                            self.emit_bound_value(unit, is_patch, &path_bv)?;
                            {
                                let caller_b = if is_patch {
                                    &mut unit.patch
                                } else {
                                    &mut unit.mount
                                };
                                let caller_rcv = caller_b.capture_parent_local(
                                    relay_loc,
                                    &relay_name,
                                    false,
                                    false,
                                )?;
                                caller_b.emit(Instruction::PutVarRef(caller_rcv));
                            }
                            let cb_rcv =
                                cb.capture_parent_local(relay_loc, &relay_name, false, false)?;
                            cb.emit(Instruction::GetVarRef(cb_rcv));
                            idx = p;
                            continue;
                        }
                        Some(BoundValue::PreambleLocal {
                            relay_bundle_loc, ..
                        }) => {
                            let rcv = cb.capture_parent_local(
                                *relay_bundle_loc,
                                "__pui_ploc",
                                false,
                                false,
                            )?;
                            cb.emit(Instruction::GetVarRef(rcv));
                        }
                        Some(BoundValue::ConstNum(n)) => cb.push_f64(*n)?,
                        Some(BoundValue::ConstBool(v)) => cb.push_bool(*v),
                        Some(BoundValue::ConstStr(s)) => cb.push_str(s)?,
                        _ => {
                            if let Some((b_loc, is_lex, b_name)) =
                                self.resolve_closure_to_bundle_local(mod_id, child_fid, cv)
                            {
                                let mcv = cb.capture_parent_local(b_loc, &b_name, is_lex, false)?;
                                cb.emit(if is_lex {
                                    Instruction::GetVarRefCheck(mcv)
                                } else {
                                    Instruction::GetVarRef(mcv)
                                });
                            } else if let Some(gname) =
                                self.prog.resolve_fn_global_name(mod_id, child_fid, cv)
                            {
                                let g_cv = self.linker.ensure_global(&gname)?;
                                let mg = cb.capture_parent_global(g_cv, &gname)?;
                                cb.emit(Instruction::GetVar(mg));
                            } else {
                                cb.emit(Instruction::Undefined);
                            }
                        }
                    }
                }
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[child_fid], kc)
                    {
                        cb.get_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::GetField2(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[child_fid], kc)
                    {
                        cb.get_field2(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::PutField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[child_fid], kc)
                    {
                        cb.put_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::DefineField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[child_fid], kc)
                    {
                        cb.define_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::GetVar(cv) | Instruction::GetVarUndef(cv)) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, child_fid, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = cb.capture_parent_global(g_cv, &gname)?;
                        cb.emit(Instruction::GetVar(mg));
                    } else {
                        cb.emit(Instruction::Undefined);
                    }
                }
                IrOp::TemplateCall {
                    argument_count,
                    method: _,
                } => {
                    cb.emit(Instruction::CallMethod(argument_count as u16));
                }
                IrOp::Bytecode(Instruction::IfFalse(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        cb.emit_jump(JumpOp::IfFalse, lbl);
                    }
                }
                IrOp::Bytecode(Instruction::IfTrue(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        cb.emit_jump(JumpOp::IfTrue, lbl);
                    }
                }
                IrOp::Bytecode(Instruction::Goto(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        cb.emit_jump(JumpOp::Goto, lbl);
                    }
                }
                IrOp::PushConstant(kc) => {
                    match &self.prog.modules[mod_id].tree.functions[child_fid].constants
                        [kc as usize]
                    {
                        IrConstant::Primitive(PrimitiveValue::String(s))
                        | IrConstant::AtomString(s) => {
                            cb.push_str(&s.to_utf8_lossy())?;
                        }
                        IrConstant::Primitive(PrimitiveValue::Float(f)) => cb.push_f64(*f)?,
                        IrConstant::Primitive(PrimitiveValue::Int(n)) => cb.push_i32(*n),
                        _ => cb.emit(Instruction::Undefined),
                    }
                }
                IrOp::Bytecode(insn)
                    if !matches!(
                        insn,
                        Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_)
                    ) =>
                {
                    cb.emit(insn);
                }
                _ => {}
            }
            idx += 1;
        }
        if let Some(&lbl) = op_labels.get(&ops_len) {
            cb.bind_label(lbl)?;
        }
        let uf = cb.finish("__pui_closure.ts", self.schemas.clone())?;
        let loc =
            self.linker
                .bundle
                .alloc_local(Some(&fn_name), false, false, TsTypeHint::Unknown)?;
        let c = self.linker.bundle.add_child(uf)?;
        self.fn_inits.push((loc, c));
        Ok((fn_name, loc))
    }

    // ========================================================================
    // Hoisted Event Handler Functions & Central Dispatcher (`Implementation §2.6`)
    // ========================================================================

    fn emit_hoisted_node_events(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        event_attrs: &[(i32, FrontEndJsxAttrValue)],
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let mut combined_mask = 0i32;
        let mut arms: Vec<(i32, (String, u16))> = Vec::new();
        let group_id = self.next_group_id;

        for (ev_mask, attr_val) in event_attrs {
            let Some((h_mod, h_fn, h_env)) =
                self.resolve_event_handler_arrow(mod_id, owner_fn, attr_val, env)
            else {
                continue;
            };
            let fn_ref =
                self.compile_hoisted_handler_fn(unit, group_id, h_mod, h_fn, *ev_mask, &h_env)?;
            combined_mask |= *ev_mask;
            arms.push((*ev_mask, fn_ref));
        }

        if combined_mask == 0 || arms.is_empty() {
            return Ok(());
        }

        self.next_group_id += 1;
        self.event_groups.push(HoistedEventGroup { group_id, arms });

        // Emit `__pui_bindEvent(__pui_NODES[nb + node_slot], combined_mask, group_id, inst)` on `mount`!
        let be_cv =
            unit.mount
                .capture_parent_local(self.k.bind_event, "__pui_bindEvent", false, false)?;
        unit.mount.emit(Instruction::GetVarRef(be_cv));
        Self::emit_read_nodes_slot(&mut unit.mount, self.k.nodes, unit.m_nb, node_slot)?;
        unit.mount.push_i32(combined_mask);
        unit.mount.push_i32(group_id);
        unit.mount.emit(Instruction::GetLocal(unit.m_inst));
        unit.mount.emit(Instruction::Call(4));
        unit.mount.emit(Instruction::Drop);
        Ok(())
    }

    fn resolve_event_handler_arrow(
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
            return Some((cm, cf, *cenv));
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
                        return Some((cm, cf, *cenv));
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

    /// Compile an event handler arrow directly as an ordinary hoisted function
    /// `__pui_h_g{group_id}_e{ev_mask}(inst, cnb, csb, lnb, lsb, a0, a1) => void`
    /// (`Implementation §2.6`, Step 7 — no `HandlerStmt` mini-language).
    fn compile_hoisted_handler_fn(
        &mut self,
        unit: &mut UnitBuilders,
        group_id: i32,
        mod_id: ModuleId,
        arrow_fn_id: FunctionId,
        ev_mask: i32,
        outer_env: &ViewEnv,
    ) -> Result<(String, u16), String> {
        let mut h_env = self.derive_child_closure_env(mod_id, arrow_fn_id, outer_env);
        let param_cnt = self.prog.modules[mod_id].tree.functions[arrow_fn_id]
            .parameters
            .len();
        for p in 0..param_cnt {
            h_env.args.insert(
                p as u16,
                BoundValue::UnitArg {
                    arg_idx: (1000 + p) as u16, // sentinel `1000` = `evArg0` (`Arg(5)`), `1001` = `evArg1` (`Arg(6)`)
                    is_string: matches!(ev_mask, EVT_INPUT | EVT_SUBMIT | EVT_SWIPE),
                },
            );
        }
        self.bind_function_param_locals(mod_id, arrow_fn_id, &mut h_env);

        let fn_name = format!("__pui_h_g{group_id}_e{ev_mask}");
        let mut hb = StackFnBuilder::new(Some(&fn_name));
        hb.add_param("inst", TsTypeHint::Number)?;
        hb.add_param("cnb", TsTypeHint::Number)?;
        hb.add_param("csb", TsTypeHint::Number)?;
        hb.add_param("lnb", TsTypeHint::Number)?;
        hb.add_param("lsb", TsTypeHint::Number)?;
        hb.add_param("a0", TsTypeHint::Unknown)?;
        hb.add_param("a1", TsTypeHint::Unknown)?;

        let ops_len = self.prog.modules[mod_id].tree.functions[arrow_fn_id]
            .ops
            .len();
        let mut local_slots: BTreeMap<u16, u16> = BTreeMap::new();
        self.emit_handler_ir_slice(
            unit,
            &mut hb,
            mod_id,
            arrow_fn_id,
            0..ops_len,
            &mut h_env,
            &mut local_slots,
            ev_mask,
            None,
            None,
            0,
        )?;
        hb.emit(Instruction::Undefined);
        hb.emit(Instruction::Return);

        let uf = hb.finish("__pui_handler.ts", self.schemas.clone())?;
        let loc =
            self.linker
                .bundle
                .alloc_local(Some(&fn_name), false, false, TsTypeHint::Unknown)?;
        let c = self.linker.bundle.add_child(uf)?;
        self.fn_inits.push((loc, c));
        Ok((fn_name, loc))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_handler_ir_slice(
        &mut self,
        unit: &mut UnitBuilders,
        hb: &mut StackFnBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeMap<u16, u16>,
        ev_mask: i32,
        expected_kind: Option<FlatScalarKind>,
        inline_ret: Option<(LabelId, u16)>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 16 || range.is_empty() {
            return Ok(());
        }

        // Pre-allocate labels for every internal jump target inside `range` (including `range.end`)
        let mut op_labels: BTreeMap<usize, LabelId> = BTreeMap::new();
        {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            for idx in range.clone() {
                if let IrOp::Bytecode(
                    Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Goto(t),
                ) = ops[idx].op
                {
                    let tu = t as usize;
                    if tu >= range.start && tu <= range.end {
                        op_labels.entry(tu).or_insert_with(|| hb.new_label());
                    }
                }
            }
        }

        let mut idx = range.start;
        while idx < range.end {
            if let Some(&lbl) = op_labels.get(&idx) {
                hb.bind_label(lbl)?;
            }

            // 1. Direct `tx(targetSlice, ...args)` or `update(targetSlice, d => ...)` call
            if let Some(next_idx) = self.try_emit_handler_tx_call(
                unit,
                hb,
                mod_id,
                fn_id,
                idx,
                range.end,
                h_env,
                local_slots,
                ev_mask,
                &op_labels,
                depth,
            )? {
                idx = next_idx;
                continue;
            }

            // 2. Callback prop call `props.onSelect(arg0, ...)` or destructured `onSelect(arg0, ...)`
            if let Some(next_idx) = self.try_emit_handler_callback_call(
                unit,
                hb,
                mod_id,
                fn_id,
                idx,
                range.end,
                h_env,
                local_slots,
                ev_mask,
                &op_labels,
                depth,
            )? {
                idx = next_idx;
                continue;
            }

            // 3. `local` transient field write (`ui.open = ...`, `ui.hits += d`, `ui.hits++`)
            if let Some(next_idx) = self.try_emit_handler_local_write(
                unit,
                hb,
                mod_id,
                fn_id,
                idx,
                range.end,
                h_env,
                local_slots,
                ev_mask,
                &op_labels,
                depth,
            )? {
                idx = next_idx;
                continue;
            }

            // 4. `local` transient field read (`ui.open`, `ui.hits`, `ui.text`)
            if idx + 1 < range.end
                && !op_labels.contains_key(&(idx + 1))
                && let Some(BoundValue::LocalRecord { fields }) =
                    self.resolve_bound_value_of_slice(mod_id, fn_id, idx..(idx + 1), h_env)
                && let IrOp::Bytecode(Instruction::GetField(kc)) =
                    self.prog.modules[mod_id].tree.functions[fn_id].ops[idx + 1].op
                && let Some(fnm) =
                    ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                && let Some(slot) = fields.get(&fnm)
            {
                self.emit_handler_local_slot_read(hb, slot)?;
                idx += 2;
                continue;
            }

            // 5. Bound view expression / captured value read (`ModelPath`, `UnitArg`, `PropsObject.field`,
            //    `PreambleLocal`, `CallerExpr`, `Const*`, `HandlerLocal`)
            if let Some(next_idx) = self.try_emit_handler_bound_read(
                unit,
                hb,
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
            )? {
                idx = next_idx;
                continue;
            }

            // 6. Ordinary JS bytecode instruction
            let op_clone = crate::engine::compiler::ui::emitter::clone_spanned_ir_op(
                &self.prog.modules[mod_id].tree.functions[fn_id].ops[idx],
            )
            .op;
            match op_clone {
                IrOp::Bytecode(Instruction::GetArg(a)) => match h_env.args.get(&a) {
                    Some(BoundValue::UnitArg { arg_idx: 1000, .. }) => {
                        hb.emit(Instruction::GetArg(5));
                    }
                    Some(BoundValue::UnitArg { arg_idx: 1001, .. }) => {
                        hb.emit(Instruction::GetArg(6));
                    }
                    Some(BoundValue::HandlerLocal(hloc)) => {
                        hb.emit(Instruction::GetLocal(*hloc));
                    }
                    _ => hb.emit(Instruction::Undefined),
                },
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    if let Some(&sl) = local_slots.get(&l) {
                        hb.emit(Instruction::GetLocal(sl));
                    } else if let Some(BoundValue::UnitArg { arg_idx: 1000, .. }) =
                        h_env.locals.get(&l)
                    {
                        hb.emit(Instruction::GetArg(5));
                    } else if let Some(BoundValue::UnitArg { arg_idx: 1001, .. }) =
                        h_env.locals.get(&l)
                    {
                        hb.emit(Instruction::GetArg(6));
                    } else if let Some(BoundValue::HandlerLocal(hloc)) = h_env.locals.get(&l) {
                        hb.emit(Instruction::GetLocal(*hloc));
                    } else {
                        hb.emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(
                    Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l)
                    | Instruction::InitializeLocal(l),
                ) => {
                    let sl = if let Some(&s) = local_slots.get(&l) {
                        s
                    } else {
                        let s = hb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        local_slots.insert(l, s);
                        s
                    };
                    // If a local is written dynamically inside the handler body, drop any stale
                    // static binding so subsequent reads read the handler local slot.
                    h_env.locals.remove(&l);
                    hb.emit(Instruction::PutLocal(sl));
                }
                IrOp::Bytecode(Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)) => {
                    let sl = if let Some(&s) = local_slots.get(&l) {
                        s
                    } else {
                        let s = hb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        local_slots.insert(l, s);
                        s
                    };
                    h_env.locals.remove(&l);
                    hb.emit(Instruction::SetLocal(sl));
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
                        let mcv = hb.capture_parent_local(b_loc, &b_name, is_lex, false)?;
                        hb.emit(if is_lex {
                            Instruction::GetVarRefCheck(mcv)
                        } else {
                            Instruction::GetVarRef(mcv)
                        });
                    } else if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hb.capture_parent_global(g_cv, &gname)?;
                        hb.emit(Instruction::GetVar(mg));
                    } else {
                        hb.emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(Instruction::GetVar(cv) | Instruction::GetVarUndef(cv)) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hb.capture_parent_global(g_cv, &gname)?;
                        hb.emit(Instruction::GetVar(mg));
                    } else {
                        hb.emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hb.get_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::GetField2(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hb.get_field2(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::PutField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hb.put_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::DefineField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hb.define_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::Return) => {
                    if let Some((ret_lbl, ret_loc)) = inline_ret {
                        hb.emit(Instruction::PutLocal(ret_loc));
                        hb.emit_jump(JumpOp::Goto, ret_lbl);
                    } else {
                        hb.emit(Instruction::Return);
                    }
                }
                IrOp::Bytecode(Instruction::IfFalse(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        hb.emit_jump(JumpOp::IfFalse, lbl);
                    }
                }
                IrOp::Bytecode(Instruction::IfTrue(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        hb.emit_jump(JumpOp::IfTrue, lbl);
                    }
                }
                IrOp::Bytecode(Instruction::Goto(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        hb.emit_jump(JumpOp::Goto, lbl);
                    }
                }
                IrOp::TemplateCall {
                    argument_count,
                    method: _,
                } => {
                    hb.emit(Instruction::CallMethod(argument_count as u16));
                }
                IrOp::PushConstant(kc) => {
                    match &self.prog.modules[mod_id].tree.functions[fn_id].constants[kc as usize] {
                        IrConstant::Primitive(PrimitiveValue::String(s))
                        | IrConstant::AtomString(s) => {
                            hb.push_str(&s.to_utf8_lossy())?;
                        }
                        IrConstant::Primitive(PrimitiveValue::Float(f)) => hb.push_f64(*f)?,
                        IrConstant::Primitive(PrimitiveValue::Int(n)) => hb.push_i32(*n),
                        _ => hb.emit(Instruction::Undefined),
                    }
                }
                IrOp::Bytecode(insn)
                    if !matches!(
                        insn,
                        Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_)
                    ) =>
                {
                    hb.emit(insn);
                }
                _ => {}
            }
            idx += 1;
        }

        if let Some(&lbl) = op_labels.get(&range.end) {
            hb.bind_label(lbl)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_tx_call(
        &mut self,
        unit: &mut UnitBuilders,
        hb: &mut StackFnBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeMap<u16, u16>,
        ev_mask: i32,
        op_labels: &BTreeMap<usize, LabelId>,
        depth: usize,
    ) -> Result<Option<usize>, String> {
        enum CallKind {
            Tx(usize),
            InlineUpdate,
        }
        let call_kind = {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                ops[cursor].op
            else {
                return Ok(None);
            };
            match self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv) {
                Some(ResolvedSymbol::Tx(tidx)) => CallKind::Tx(tidx),
                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Update)) => CallKind::InlineUpdate,
                _ => return Ok(None),
            }
        };

        let (call_pc, mut argc, arg_slices) = {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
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
            let Some(f) = found else {
                return Ok(None);
            };
            f
        };

        let tx_idx = match call_kind {
            CallKind::Tx(tidx) => tidx,
            CallKind::InlineUpdate => {
                if argc != 2 {
                    return Ok(None);
                }
                let Some(site) = self.prog.inline_update_txs.get(&(mod_id, fn_id, cursor)) else {
                    return Ok(None);
                };
                argc = 1;
                site.tx_idx
            }
        };

        let txm = self.tx_out.txs[tx_idx].clone();
        let target_bv =
            self.resolve_bound_value_of_slice(mod_id, fn_id, arg_slices[0].clone(), h_env);
        let (lens_id, row_key_cap, extra_outer_key_caps) =
            self.resolve_handler_target_lens(unit, target_bv.as_ref(), &txm.slice_type)?;

        // Check whether every user payload argument is a flat scalar (or inferred scalar)
        let mut scalar_kinds = Vec::with_capacity(argc - 1);
        let mut all_scalar = true;
        for (ai, ar) in arg_slices[1..argc].iter().enumerate() {
            match txm.user_arg_shapes.get(ai).and_then(|s| s.as_ref()) {
                Some(FlatArgShape::Scalar(k)) => scalar_kinds.push(*k),
                None => scalar_kinds.push(self.infer_handler_arg_scalar_kind(
                    mod_id,
                    fn_id,
                    ar.clone(),
                    h_env,
                )),
                _ => {
                    all_scalar = false;
                    break;
                }
            }
        }

        if all_scalar {
            // Evaluate all user payload expressions FIRST (into locals) so nested calls or
            // arbitrary expressions never interleave with the AOT message builder!
            let mut arg_locals = Vec::with_capacity(scalar_kinds.len());
            for (ai, ar) in arg_slices[1..argc].iter().enumerate() {
                let sk = scalar_kinds[ai];
                let tmp = hb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                self.emit_handler_ir_slice(
                    unit,
                    hb,
                    mod_id,
                    fn_id,
                    ar.clone(),
                    h_env,
                    local_slots,
                    ev_mask,
                    Some(sk),
                    None,
                    depth + 1,
                )?;
                hb.emit(Instruction::PutLocal(tmp));
                arg_locals.push((sk, tmp));
            }

            let bam_cv = hb.capture_parent_local(
                self.k.begin_aot_msg,
                "__pui_beginAotMessage",
                false,
                false,
            )?;
            let cam_cv = hb.capture_parent_local(
                self.k.commit_aot_msg,
                "__pui_commitAotMessage",
                false,
                false,
            )?;
            let as_loc = hb.alloc_local(None, false, false, TsTypeHint::Number)?;
            hb.emit(Instruction::GetVarRef(bam_cv));
            hb.emit(Instruction::Call(0));
            hb.emit(Instruction::PutLocal(as_loc));

            for (sk, tmp) in &arg_locals {
                let (pfn_loc, pfn_name) = match sk {
                    FlatScalarKind::Number => (self.k.push_arg_num, "__pui_pushArgNum"),
                    FlatScalarKind::Boolean => (self.k.push_arg_bool, "__pui_pushArgBool"),
                    FlatScalarKind::String => (self.k.push_arg_str, "__pui_pushArgStr"),
                };
                let pcv = hb.capture_parent_local(pfn_loc, pfn_name, false, false)?;
                hb.emit(Instruction::GetVarRef(pcv));
                hb.emit(Instruction::GetLocal(*tmp));
                hb.emit(Instruction::Call(1));
                hb.emit(Instruction::Drop);
            }
            for (sk, cap_off) in &extra_outer_key_caps {
                let (pfn_loc, pfn_name) = match sk {
                    FlatScalarKind::Number => (self.k.push_arg_num, "__pui_pushArgNum"),
                    FlatScalarKind::Boolean => (self.k.push_arg_bool, "__pui_pushArgBool"),
                    FlatScalarKind::String => (self.k.push_arg_str, "__pui_pushArgStr"),
                };
                let pcv = hb.capture_parent_local(pfn_loc, pfn_name, false, false)?;
                hb.emit(Instruction::GetVarRef(pcv));
                self.emit_handler_cap_slot_read(hb, *sk, *cap_off)?;
                hb.emit(Instruction::Call(1));
                hb.emit(Instruction::Drop);
            }

            hb.emit(Instruction::GetVarRef(cam_cv));
            hb.push_i32(i32::from(txm.tx_id));
            hb.push_i32(i32::from(lens_id));
            match row_key_cap {
                Some((false, off)) => {
                    self.emit_handler_cap_slot_read(hb, FlatScalarKind::Number, off)?;
                    hb.push_str("")?;
                }
                Some((true, off)) => {
                    hb.push_i32(0);
                    self.emit_handler_cap_slot_read(hb, FlatScalarKind::String, off)?;
                }
                None => {
                    hb.push_i32(0);
                    hb.push_str("")?;
                }
            }
            hb.emit(Instruction::GetLocal(as_loc));
            hb.push_i32((arg_locals.len() + extra_outer_key_caps.len()) as i32);
            hb.emit(Instruction::Call(6));
            hb.emit(Instruction::Drop);
        } else {
            // Non-scalar (`FlatRecord`, e.g. `{ x: 1, y: 2 }` or `Result`): synthesize a zero-capture
            // argument-builder function and dispatch via `__pui_dispatch`!
            let (fb_name, fb_loc) = self.synthesize_handler_complex_args_fn(
                unit,
                mod_id,
                fn_id,
                &arg_slices[1..],
                h_env,
            )?;
            let disp_cv =
                hb.capture_parent_local(self.k.dispatch_generic, "__pui_dispatch", false, false)?;
            let fb_cv = hb.capture_parent_local(fb_loc, &fb_name, false, false)?;
            hb.emit(Instruction::GetVarRef(disp_cv));
            hb.push_i32(i32::from(txm.tx_id));
            hb.emit(Instruction::ArrayFrom(0));
            hb.emit(Instruction::GetVarRef(fb_cv));
            hb.emit(Instruction::GetArg(0)); // `inst`
            hb.emit(Instruction::Call(1));
            hb.emit(Instruction::Call(3));
            hb.emit(Instruction::Drop);
        }

        let consume_drop = call_pc + 1 < limit
            && !op_labels.contains_key(&(call_pc + 1))
            && matches!(
                self.prog.modules[mod_id].tree.functions[fn_id].ops[call_pc + 1].op,
                IrOp::Bytecode(Instruction::Drop)
            );
        if consume_drop {
            Ok(Some(call_pc + 2))
        } else {
            hb.emit(Instruction::Undefined);
            Ok(Some(call_pc + 1))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_callback_call(
        &mut self,
        unit: &mut UnitBuilders,
        hb: &mut StackFnBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeMap<u16, u16>,
        ev_mask: i32,
        op_labels: &BTreeMap<usize, LabelId>,
        depth: usize,
    ) -> Result<Option<usize>, String> {
        // Match either:
        // (a) `props.onSelect(arg0, ...)` (`<props>; GetField2(pname); <args>; CallMethod(argc)`)
        // (b) destructured callback prop `onSelect(arg0, ...)` (`<cb>; <args>; Call(argc)`)
        let matched = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if cursor + 2 < limit
                && let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op
                && let Some(pname) = ir_const_string(func, kc)
                && let Some(BoundValue::PropsObject(pmap)) =
                    self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), h_env)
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
            } else if let Some(bv @ BoundValue::CallbackArrow { .. }) =
                self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), h_env)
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

        let Some((call_pc, cb_opt, arg_slices)) = matched else {
            return Ok(None);
        };

        let consume_drop = call_pc + 1 < limit
            && !op_labels.contains_key(&(call_pc + 1))
            && matches!(
                self.prog.modules[mod_id].tree.functions[fn_id].ops[call_pc + 1].op,
                IrOp::Bytecode(Instruction::Drop)
            );

        let Some(BoundValue::CallbackArrow {
            mod_id: cb_mod,
            arrow_fn_id: cb_fn,
            env: cb_env,
        }) = cb_opt
        else {
            if !consume_drop {
                hb.emit(Instruction::Undefined);
            }
            return Ok(Some(call_pc + 1 + usize::from(consume_drop)));
        };

        // Bind callback arguments: symbolic view values (`ModelPath`, `LocalRecord`, `PropsObject`,
        // `CallbackArrow`, constants) pass symbolically so `tx(r)` lens resolution still sees them;
        // runtime expressions (including event args, arithmetic, local reads) evaluate into handler locals!
        let mut sub_h_env = self.derive_child_closure_env(cb_mod, cb_fn, &cb_env);
        for (ai, ar) in arg_slices.iter().enumerate() {
            let trimmed = self.trim_ir_range(mod_id, fn_id, ar.clone());
            let symbolic = self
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
                let arg_loc = hb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                self.emit_handler_ir_slice(
                    unit,
                    hb,
                    mod_id,
                    fn_id,
                    trimmed,
                    h_env,
                    local_slots,
                    ev_mask,
                    None,
                    None,
                    depth + 1,
                )?;
                hb.emit(Instruction::PutLocal(arg_loc));
                sub_h_env
                    .args
                    .insert(ai as u16, BoundValue::HandlerLocal(arg_loc));
            }
        }
        self.bind_function_param_locals(cb_mod, cb_fn, &mut sub_h_env);

        let ret_lbl = hb.new_label();
        let ret_loc = hb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
        hb.emit(Instruction::Undefined);
        hb.emit(Instruction::PutLocal(ret_loc));

        let cb_len = self.prog.modules[cb_mod].tree.functions[cb_fn].ops.len();
        let mut sub_locals: BTreeMap<u16, u16> = BTreeMap::new();
        self.emit_handler_ir_slice(
            unit,
            hb,
            cb_mod,
            cb_fn,
            0..cb_len,
            &mut sub_h_env,
            &mut sub_locals,
            ev_mask,
            None,
            Some((ret_lbl, ret_loc)),
            depth + 1,
        )?;
        hb.bind_label(ret_lbl)?;

        if !consume_drop {
            hb.emit(Instruction::GetLocal(ret_loc));
        }
        Ok(Some(call_pc + 1 + usize::from(consume_drop)))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_local_write(
        &mut self,
        unit: &mut UnitBuilders,
        hb: &mut StackFnBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeMap<u16, u16>,
        ev_mask: i32,
        op_labels: &BTreeMap<usize, LabelId>,
        depth: usize,
    ) -> Result<Option<usize>, String> {
        let base_fields = {
            let Some(BoundValue::LocalRecord { fields }) =
                self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), h_env)
            else {
                return Ok(None);
            };
            fields
        };

        // Match postfix update `ui.x++` / `ui.x--` (`<local>; GetField2(kc); PostInc|PostDec; Perm3; PutField(kc); [Drop]`)
        let postfix_match = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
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
                let is_inc = matches!(ops[cursor + 2].op, IrOp::Bytecode(Instruction::PostInc));
                let has_drop = cursor + 5 < limit
                    && !op_labels.contains_key(&(cursor + 5))
                    && matches!(ops[cursor + 5].op, IrOp::Bytecode(Instruction::Drop));
                Some((fnm, is_inc, has_drop, cursor + 5 + usize::from(has_drop)))
            } else {
                None
            }
        };
        if let Some((prop_name, is_inc, has_drop, stmt_end)) = postfix_match
            && let Some(slot @ LocalFieldSlot::Num { off, .. }) = base_fields.get(&prop_name)
        {
            let old_tmp = hb.alloc_local(None, false, false, TsTypeHint::Number)?;
            let new_tmp = hb.alloc_local(None, false, false, TsTypeHint::Number)?;
            self.emit_handler_local_slot_read(hb, slot)?;
            hb.emit(Instruction::PutLocal(old_tmp));
            hb.emit(Instruction::GetLocal(old_tmp));
            hb.push_i32(1);
            hb.emit(if is_inc {
                Instruction::Add
            } else {
                Instruction::Sub
            });
            hb.emit(Instruction::PutLocal(new_tmp));
            self.emit_handler_local_slot_write(hb, *off, false, new_tmp)?;
            if !has_drop {
                hb.emit(Instruction::GetLocal(old_tmp));
            }
            return Ok(Some(stmt_end));
        }

        // Match compound write (`<local>; GetField2(kc); <modify>; Insert2; PutField(kc); [Drop]`)
        // or simple write (`<local>; <rhs>; Insert2; PutField(kc); [Drop]`)
        let write_match = {
            let func = &self.prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            if cursor + 1 < limit
                && let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op
                && let Some(fnm) = ir_const_string(func, kc)
            {
                // `GetField2(kc)` leaves `[obj, old_val]` on stack -> walk from `cursor + 2` with `depth = 1`
                let mut depth: i32 = 1;
                let mut found_ve = None;
                let mut p = cursor + 2;
                while p < limit {
                    if depth == 1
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
                    if depth < pops {
                        break;
                    }
                    depth = depth - pops + pushes;
                    p += 1;
                }
                found_ve.map(|ve| {
                    let has_drop = ve + 2 < limit
                        && !op_labels.contains_key(&(ve + 2))
                        && matches!(ops[ve + 2].op, IrOp::Bytecode(Instruction::Drop));
                    (
                        fnm,
                        true,
                        (cursor + 2)..ve,
                        has_drop,
                        ve + 2 + usize::from(has_drop),
                    )
                })
            } else if let Some(ve) = find_n_values_end_until(ops, cursor + 1, limit, 1, |ve| {
                ve + 1 < limit
                    && matches!(ops[ve].op, IrOp::Bytecode(Instruction::Insert2))
                    && matches!(ops[ve + 1].op, IrOp::Bytecode(Instruction::PutField(_)))
            }) && let IrOp::Bytecode(Instruction::PutField(kc)) = ops[ve + 1].op
                && let Some(fnm) = ir_const_string(func, kc)
            {
                let has_drop = ve + 2 < limit
                    && !op_labels.contains_key(&(ve + 2))
                    && matches!(ops[ve + 2].op, IrOp::Bytecode(Instruction::Drop));
                Some((
                    fnm,
                    false,
                    (cursor + 1)..ve,
                    has_drop,
                    ve + 2 + usize::from(has_drop),
                ))
            } else {
                None
            }
        };
        let Some((prop_name, is_compound, rhs_range, has_drop, stmt_end)) = write_match else {
            return Ok(None);
        };
        let Some(slot) = base_fields.get(&prop_name) else {
            return Ok(None);
        };

        let (off, is_str, expected_sk) = match slot {
            LocalFieldSlot::Num { off, is_bool } => (
                *off,
                false,
                if *is_bool {
                    FlatScalarKind::Boolean
                } else {
                    FlatScalarKind::Number
                },
            ),
            LocalFieldSlot::Str { off } => (*off, true, FlatScalarKind::String),
            LocalFieldSlot::Val { .. } => return Ok(None),
        };

        if is_compound {
            // Push the current local slot value, then emit `<modify>` ops directly on top of it!
            self.emit_handler_local_slot_read(hb, slot)?;
            self.emit_handler_ir_slice(
                unit,
                hb,
                mod_id,
                fn_id,
                rhs_range,
                h_env,
                local_slots,
                ev_mask,
                Some(expected_sk),
                None,
                depth + 1,
            )?;
        } else {
            self.emit_handler_ir_slice(
                unit,
                hb,
                mod_id,
                fn_id,
                rhs_range,
                h_env,
                local_slots,
                ev_mask,
                Some(expected_sk),
                None,
                depth + 1,
            )?;
        }

        let val_tmp = hb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
        hb.emit(Instruction::PutLocal(val_tmp));
        self.emit_handler_local_slot_write(hb, off, is_str, val_tmp)?;
        if !has_drop {
            hb.emit(Instruction::GetLocal(val_tmp));
        }
        Ok(Some(stmt_end))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_bound_read(
        &mut self,
        unit: &mut UnitBuilders,
        hb: &mut StackFnBuilder,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        limit: usize,
        h_env: &mut ViewEnv,
        local_slots: &mut BTreeMap<u16, u16>,
        ev_mask: i32,
        expected_kind: Option<FlatScalarKind>,
        op_labels: &BTreeMap<usize, LabelId>,
        depth: usize,
    ) -> Result<Option<usize>, String> {
        // Only intercept ops that can start a view-bound expression (`GetArg`, `GetLocal`, `GetVarRef`)
        let is_ident_start = matches!(
            self.prog.modules[mod_id].tree.functions[fn_id].ops[cursor].op,
            IrOp::Bytecode(
                Instruction::GetArg(_)
                    | Instruction::GetLocal(_)
                    | Instruction::GetLocalCheck(_)
                    | Instruction::GetVarRef(_)
                    | Instruction::GetVarRefCheck(_)
            )
        );
        if !is_ident_start {
            return Ok(None);
        }

        // Do NOT intercept handler-local variables written inside this handler body
        if let IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) =
            self.prog.modules[mod_id].tree.functions[fn_id].ops[cursor].op
            && local_slots.contains_key(&l)
        {
            return Ok(None);
        }

        // Find the longest field-access chain `cursor..chain_end` that resolves to a `BoundValue`
        // (and extend one more `GetField("length")` on `ModelPath { ty: Some(ModelType::Array(_)) }`)
        let mut best: Option<(usize, BoundValue, bool)> = None;
        let mut end = cursor + 1;
        while end <= limit {
            if end > cursor + 1 && op_labels.contains_key(&(end - 1)) {
                break;
            }
            if let Some(bv) = self.resolve_bound_value_of_slice(mod_id, fn_id, cursor..end, h_env) {
                best = Some((end, bv, false));
                if end < limit
                    && !op_labels.contains_key(&end)
                    && matches!(
                        self.prog.modules[mod_id].tree.functions[fn_id].ops[end].op,
                        IrOp::Bytecode(Instruction::GetField(_))
                    )
                {
                    end += 1;
                    continue;
                }
            } else if let Some((
                prev_end,
                BoundValue::ModelPath {
                    ty: Some(ModelType::Array(_)),
                    ..
                },
                false,
            )) = &best
                && *prev_end == end - 1
                && let IrOp::Bytecode(Instruction::GetField(kc)) =
                    self.prog.modules[mod_id].tree.functions[fn_id].ops[end - 1].op
                && ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc).as_deref()
                    == Some("length")
            {
                let prev_bv = best.as_ref().unwrap().1.clone();
                best = Some((end, prev_bv, true));
            }
            break;
        }

        let Some((chain_end, bv, is_array_length)) = best else {
            return Ok(None);
        };

        match bv {
            BoundValue::ConstNum(n) => {
                hb.push_f64(n)?;
                Ok(Some(chain_end))
            }
            BoundValue::ConstBool(v) => {
                hb.push_bool(v);
                Ok(Some(chain_end))
            }
            BoundValue::ConstStr(s) => {
                hb.push_str(&s)?;
                Ok(Some(chain_end))
            }
            BoundValue::ConstUndefined => {
                hb.emit(Instruction::Undefined);
                Ok(Some(chain_end))
            }
            BoundValue::UnitArg { arg_idx: 1000, .. } => {
                hb.emit(Instruction::GetArg(5));
                Ok(Some(chain_end))
            }
            BoundValue::UnitArg { arg_idx: 1001, .. } => {
                hb.emit(Instruction::GetArg(6));
                Ok(Some(chain_end))
            }
            BoundValue::HandlerLocal(hloc) => {
                hb.emit(Instruction::GetLocal(hloc));
                Ok(Some(chain_end))
            }
            BoundValue::CallerExpr {
                mod_id: cm,
                fn_id: cf,
                range: cr,
                env: cenv,
            } => {
                let mut sub_env = (*cenv).clone();
                if self.slice_uses_handler_event_arg(cm, cf, cr.clone(), &sub_env)
                    || self.slice_uses_handler_local(cm, cf, cr.clone(), &sub_env)
                {
                    let mut sub_locals = BTreeMap::new();
                    self.emit_handler_ir_slice(
                        unit,
                        hb,
                        cm,
                        cf,
                        cr,
                        &mut sub_env,
                        &mut sub_locals,
                        ev_mask,
                        expected_kind,
                        None,
                        depth + 1,
                    )?;
                } else {
                    let sk = self.infer_handler_bound_scalar_kind(
                        cm,
                        cf,
                        cr.clone(),
                        &sub_env,
                        expected_kind,
                    );
                    let cap_off =
                        self.capture_handler_expr_in_slot(unit, cm, cf, cr, sk, &mut sub_env)?;
                    self.emit_handler_cap_slot_read(hb, sk, cap_off)?;
                }
                Ok(Some(chain_end))
            }
            BoundValue::ModelPath { .. }
            | BoundValue::UnitArg { .. }
            | BoundValue::SharedArrayElem { .. }
            | BoundValue::BuilderLocal { .. }
            | BoundValue::PreambleLocal { .. }
            | BoundValue::ValSlot { .. }
            | BoundValue::FoundLinearElem { .. } => {
                let sk = if is_array_length {
                    FlatScalarKind::Number
                } else {
                    self.infer_handler_bound_scalar_kind(
                        mod_id,
                        fn_id,
                        cursor..chain_end,
                        h_env,
                        expected_kind,
                    )
                };
                let cap_off = self.capture_handler_expr_in_slot(
                    unit,
                    mod_id,
                    fn_id,
                    cursor..chain_end,
                    sk,
                    h_env,
                )?;
                self.emit_handler_cap_slot_read(hb, sk, cap_off)?;
                Ok(Some(chain_end))
            }
            BoundValue::PropsObject(_)
            | BoundValue::LocalRecord { .. }
            | BoundValue::SlotTemplate(_)
            | BoundValue::CallbackArrow { .. } => Ok(None),
        }
    }

    fn infer_handler_bound_scalar_kind(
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

    fn capture_handler_expr_in_slot(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        kind: FlatScalarKind,
        h_env: &mut ViewEnv,
    ) -> Result<usize, String> {
        match kind {
            FlatScalarKind::String => {
                let cap_off = unit.alloc_cap_str_slot();
                for is_patch in [false, true] {
                    self.emit_expr_slice(unit, is_patch, mod_id, fn_id, range.clone(), h_env)?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let csb = if is_patch { unit.p_csb } else { unit.m_csb };
                    let v_t = b.alloc_local(None, false, false, TsTypeHint::Primitive)?;
                    b.push_str("")?;
                    b.emit(Instruction::Add);
                    b.emit(Instruction::PutLocal(v_t));
                    let cs_cv =
                        b.capture_parent_local(self.k.cap_strs, "__pui_CAP_STRS", true, true)?;
                    b.emit(Instruction::GetVarRef(cs_cv));
                    b.emit(Instruction::GetLocal(csb));
                    if cap_off > 0 {
                        b.push_i32(cap_off as i32);
                        b.emit(Instruction::Add);
                    }
                    b.emit(Instruction::GetLocal(v_t));
                    b.emit(Instruction::PutArrayEl);
                }
                Ok(cap_off)
            }
            FlatScalarKind::Boolean => {
                let cap_off = unit.alloc_cap_num_slot();
                for is_patch in [false, true] {
                    self.emit_expr_slice(unit, is_patch, mod_id, fn_id, range.clone(), h_env)?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let cnb = if is_patch { unit.p_cnb } else { unit.m_cnb };
                    let v_t = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                    b.emit(Instruction::PutLocal(v_t));
                    let cn_cv =
                        b.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
                    b.emit(Instruction::GetVarRef(cn_cv));
                    b.emit(Instruction::GetLocal(cnb));
                    if cap_off > 0 {
                        b.push_i32(cap_off as i32);
                        b.emit(Instruction::Add);
                    }
                    let f_l = b.new_label();
                    let d_l = b.new_label();
                    b.emit(Instruction::GetLocal(v_t));
                    b.emit_jump(JumpOp::IfFalse, f_l);
                    b.push_i32(1);
                    b.emit_jump(JumpOp::Goto, d_l);
                    b.bind_label(f_l)?;
                    b.push_i32(0);
                    b.bind_label(d_l)?;
                    b.emit(Instruction::PutArrayEl);
                }
                Ok(cap_off)
            }
            FlatScalarKind::Number => {
                let cap_off = unit.alloc_cap_num_slot();
                for is_patch in [false, true] {
                    self.emit_expr_slice(unit, is_patch, mod_id, fn_id, range.clone(), h_env)?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let cnb = if is_patch { unit.p_cnb } else { unit.m_cnb };
                    let v_t = b.alloc_local(None, false, false, TsTypeHint::Number)?;
                    b.emit(Instruction::PutLocal(v_t));
                    let cn_cv =
                        b.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
                    b.emit(Instruction::GetVarRef(cn_cv));
                    b.emit(Instruction::GetLocal(cnb));
                    if cap_off > 0 {
                        b.push_i32(cap_off as i32);
                        b.emit(Instruction::Add);
                    }
                    b.emit(Instruction::GetLocal(v_t));
                    b.emit(Instruction::PutArrayEl);
                }
                Ok(cap_off)
            }
        }
    }

    fn emit_handler_cap_slot_read(
        &self,
        hb: &mut StackFnBuilder,
        kind: FlatScalarKind,
        off: usize,
    ) -> Result<(), String> {
        match kind {
            FlatScalarKind::Number => {
                let cn_cv =
                    hb.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
                hb.emit(Instruction::GetVarRef(cn_cv));
                hb.emit(Instruction::GetArg(1)); // `cnb`
                if off > 0 {
                    hb.push_i32(off as i32);
                    hb.emit(Instruction::Add);
                }
                hb.emit(Instruction::GetArrayEl);
            }
            FlatScalarKind::Boolean => {
                let cn_cv =
                    hb.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
                hb.emit(Instruction::GetVarRef(cn_cv));
                hb.emit(Instruction::GetArg(1)); // `cnb`
                if off > 0 {
                    hb.push_i32(off as i32);
                    hb.emit(Instruction::Add);
                }
                hb.emit(Instruction::GetArrayEl);
                hb.push_i32(0);
                hb.emit(Instruction::StrictNeq);
            }
            FlatScalarKind::String => {
                let cs_cv =
                    hb.capture_parent_local(self.k.cap_strs, "__pui_CAP_STRS", true, true)?;
                hb.emit(Instruction::GetVarRef(cs_cv));
                hb.emit(Instruction::GetArg(2)); // `csb`
                if off > 0 {
                    hb.push_i32(off as i32);
                    hb.emit(Instruction::Add);
                }
                hb.emit(Instruction::GetArrayEl);
            }
        }
        Ok(())
    }

    fn emit_handler_local_slot_read(
        &self,
        hb: &mut StackFnBuilder,
        slot: &LocalFieldSlot,
    ) -> Result<(), String> {
        match slot {
            LocalFieldSlot::Num { off, is_bool } => {
                let ln_cv =
                    hb.capture_parent_local(self.k.loc_nums, "__pui_LOC_NUMS", true, false)?;
                hb.emit(Instruction::GetVarRef(ln_cv));
                hb.emit(Instruction::GetArg(3)); // `lnb`
                if *off > 0 {
                    hb.push_i32(*off as i32);
                    hb.emit(Instruction::Add);
                }
                hb.emit(Instruction::GetArrayEl);
                if *is_bool {
                    hb.push_i32(0);
                    hb.emit(Instruction::StrictNeq);
                }
            }
            LocalFieldSlot::Str { off } => {
                let ls_cv =
                    hb.capture_parent_local(self.k.loc_strs, "__pui_LOC_STRS", true, true)?;
                hb.emit(Instruction::GetVarRef(ls_cv));
                hb.emit(Instruction::GetArg(4)); // `lsb`
                if *off > 0 {
                    hb.push_i32(*off as i32);
                    hb.emit(Instruction::Add);
                }
                hb.emit(Instruction::GetArrayEl);
            }
            LocalFieldSlot::Val { .. } => {
                hb.emit(Instruction::Undefined);
            }
        }
        Ok(())
    }

    fn emit_handler_local_slot_write(
        &self,
        hb: &mut StackFnBuilder,
        off: usize,
        is_str: bool,
        val_tmp: u16,
    ) -> Result<(), String> {
        if is_str {
            let ls_cv = hb.capture_parent_local(self.k.loc_strs, "__pui_LOC_STRS", true, true)?;
            hb.emit(Instruction::GetVarRef(ls_cv));
            hb.emit(Instruction::GetArg(4)); // `lsb`
            if off > 0 {
                hb.push_i32(off as i32);
                hb.emit(Instruction::Add);
            }
            hb.emit(Instruction::GetLocal(val_tmp));
            hb.push_str("")?;
            hb.emit(Instruction::Add);
            hb.emit(Instruction::PutArrayEl);
        } else {
            let ln_cv = hb.capture_parent_local(self.k.loc_nums, "__pui_LOC_NUMS", true, false)?;
            hb.emit(Instruction::GetVarRef(ln_cv));
            hb.emit(Instruction::GetArg(3)); // `lnb`
            if off > 0 {
                hb.push_i32(off as i32);
                hb.emit(Instruction::Add);
            }
            hb.emit(Instruction::GetLocal(val_tmp));
            hb.emit(Instruction::Plus);
            hb.emit(Instruction::PutArrayEl);
        }
        let mld_cv = hb.capture_parent_local(
            self.k.mark_local_dirty,
            "__pui_markLocalDirty",
            false,
            false,
        )?;
        hb.emit(Instruction::GetVarRef(mld_cv));
        hb.emit(Instruction::GetArg(0)); // `inst`
        hb.push_i32(1);
        hb.emit(Instruction::Call(2));
        hb.emit(Instruction::Drop);
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn resolve_handler_target_lens(
        &mut self,
        unit: &mut UnitBuilders,
        target_bv: Option<&BoundValue>,
        fallback_slice_ty: &ModelType,
    ) -> Result<(u16, Option<(bool, usize)>, Vec<(FlatScalarKind, usize)>), String> {
        let Some(BoundValue::ModelPath {
            steps,
            ty,
            key_field,
        }) = target_bv
        else {
            return Ok((0, None, Vec::new()));
        };
        let slice_ty = ty.clone().unwrap_or_else(|| fallback_slice_ty.clone());
        if steps.is_empty() {
            return Ok((0, None, Vec::new()));
        }
        if steps.iter().all(|s| matches!(s, ModelAccessStep::Field(_))) {
            let chain: Vec<String> = steps
                .iter()
                .filter_map(|s| match s {
                    ModelAccessStep::Field(f) => Some(f.clone()),
                    _ => None,
                })
                .collect();
            let lid = self.lenses.intern(LensKind::StructPath(chain), slice_ty);
            return Ok((lid, None, Vec::new()));
        }

        // Split `steps` into array traversal levels (`Field* + ArrayIndexArg`) + trailing `Field*`!
        if steps
            .iter()
            .any(|s| matches!(s, ModelAccessStep::ArrayLast))
        {
            return Ok((0, None, Vec::new()));
        }
        let mut levels: Vec<(
            Vec<String>,
            u16,
            Option<(String, bool)>,
            Vec<ModelAccessStep>,
        )> = Vec::new();
        let mut cur_fields: Vec<String> = Vec::new();
        let mut prefix_steps: Vec<ModelAccessStep> = Vec::new();
        for st in steps {
            match st {
                ModelAccessStep::Field(f) => {
                    cur_fields.push(f.clone());
                    prefix_steps.push(st.clone());
                }
                ModelAccessStep::ArrayIndexArg {
                    arg_idx,
                    key_field: step_kf,
                } => {
                    prefix_steps.push(st.clone());
                    levels.push((
                        std::mem::take(&mut cur_fields),
                        *arg_idx,
                        step_kf.clone(),
                        prefix_steps.clone(),
                    ));
                }
                ModelAccessStep::ArrayLast => unreachable!(),
            }
        }
        let tail_fields = cur_fields;

        // Fast path: 1-level row slice `[Field*, ArrayIndexArg]` with no trailing fields
        if levels.len() == 1 && tail_fields.is_empty() {
            let (arr_chain, idx_arg, step_kf, _) = levels.into_iter().next().unwrap();
            let eff_kf = step_kf.as_ref().or(key_field.as_ref());
            if let Some((kfield, is_str)) = eff_kf {
                let lid = self.lenses.intern(
                    LensKind::ArrayRowByKey {
                        arr_chain: arr_chain.clone(),
                        key_field: kfield.clone(),
                        is_string_key: *is_str,
                    },
                    slice_ty,
                );
                if *is_str {
                    let cap_off = unit.alloc_cap_str_slot();
                    self.emit_capture_row_key_str(unit, &arr_chain, idx_arg, kfield, cap_off)?;
                    return Ok((lid, Some((true, cap_off)), Vec::new()));
                }
                let cap_off = unit.alloc_cap_num_slot();
                self.emit_capture_row_key_num(unit, &arr_chain, idx_arg, kfield, cap_off)?;
                return Ok((lid, Some((false, cap_off)), Vec::new()));
            }
            let lid = self
                .lenses
                .intern(LensKind::ArrayRowByIndex { arr_chain }, slice_ty);
            let cap_off = unit.alloc_cap_num_slot();
            self.emit_capture_unit_arg_num(unit, idx_arg, cap_off)?;
            return Ok((lid, Some((false, cap_off)), Vec::new()));
        }

        // General multi-level nested `<For>` / `<Index>` row lens (2D/3D+ or row sub-field slice)!
        if !levels.is_empty() {
            let lens_levels: Vec<crate::engine::compiler::ui::tx::ArrayLensStep> = levels
                .iter()
                .map(
                    |(chain, _, kf, _)| crate::engine::compiler::ui::tx::ArrayLensStep {
                        arr_chain: chain.clone(),
                        key: kf.clone(),
                    },
                )
                .collect();
            let lid = self.lenses.intern(
                LensKind::NestedArrayPath {
                    levels: lens_levels,
                    tail_fields,
                },
                slice_ty,
            );
            let mut extra_outer_keys: Vec<(FlatScalarKind, usize)> =
                Vec::with_capacity(levels.len().saturating_sub(1));
            let mut inner_row_key: Option<(bool, usize)> = None;
            let last_k = levels.len() - 1;
            for (k_i, (_, idx_arg, kf, psteps)) in levels.iter().enumerate() {
                let is_last = k_i == last_k;
                if let Some((kfield, is_str)) = kf {
                    if *is_str {
                        let cap_off = unit.alloc_cap_str_slot();
                        self.emit_capture_steps_key_str(unit, psteps, kfield, cap_off)?;
                        if is_last {
                            inner_row_key = Some((true, cap_off));
                        } else {
                            extra_outer_keys.push((FlatScalarKind::String, cap_off));
                        }
                    } else {
                        let cap_off = unit.alloc_cap_num_slot();
                        self.emit_capture_steps_key_num(unit, psteps, kfield, cap_off)?;
                        if is_last {
                            inner_row_key = Some((false, cap_off));
                        } else {
                            extra_outer_keys.push((FlatScalarKind::Number, cap_off));
                        }
                    }
                } else {
                    let cap_off = unit.alloc_cap_num_slot();
                    self.emit_capture_unit_arg_num(unit, *idx_arg, cap_off)?;
                    if is_last {
                        inner_row_key = Some((false, cap_off));
                    } else {
                        extra_outer_keys.push((FlatScalarKind::Number, cap_off));
                    }
                }
            }
            return Ok((lid, inner_row_key, extra_outer_keys));
        }

        Ok((0, None, Vec::new()))
    }

    fn emit_capture_steps_key_num(
        &self,
        unit: &mut UnitBuilders,
        steps: &[ModelAccessStep],
        key_field: &str,
        cap_off: usize,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let cnb = if is_patch { unit.p_cnb } else { unit.m_cnb };
            let cn_cv = b.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
            b.emit(Instruction::GetVarRef(cn_cv));
            b.emit(Instruction::GetLocal(cnb));
            if cap_off > 0 {
                b.push_i32(cap_off as i32);
                b.emit(Instruction::Add);
            }
            Self::emit_model_access_steps(b, steps)?;
            b.get_field(key_field)?;
            b.emit(Instruction::PutArrayEl);
        }
        Ok(())
    }

    fn emit_capture_steps_key_str(
        &self,
        unit: &mut UnitBuilders,
        steps: &[ModelAccessStep],
        key_field: &str,
        cap_off: usize,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let csb = if is_patch { unit.p_csb } else { unit.m_csb };
            let cs_cv = b.capture_parent_local(self.k.cap_strs, "__pui_CAP_STRS", true, true)?;
            b.emit(Instruction::GetVarRef(cs_cv));
            b.emit(Instruction::GetLocal(csb));
            if cap_off > 0 {
                b.push_i32(cap_off as i32);
                b.emit(Instruction::Add);
            }
            Self::emit_model_access_steps(b, steps)?;
            b.get_field(key_field)?;
            b.push_str("")?;
            b.emit(Instruction::Add);
            b.emit(Instruction::PutArrayEl);
        }
        Ok(())
    }

    fn emit_capture_row_key_num(
        &self,
        unit: &mut UnitBuilders,
        arr_chain: &[String],
        idx_arg: u16,
        key_field: &str,
        cap_off: usize,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let cnb = if is_patch { unit.p_cnb } else { unit.m_cnb };
            let cn_cv = b.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
            b.emit(Instruction::GetVarRef(cn_cv));
            b.emit(Instruction::GetLocal(cnb));
            if cap_off > 0 {
                b.push_i32(cap_off as i32);
                b.emit(Instruction::Add);
            }
            b.emit(Instruction::GetArg(0));
            for f in arr_chain {
                b.get_field(f)?;
            }
            b.emit(Instruction::GetArg(idx_arg));
            b.emit(Instruction::GetArrayEl);
            b.get_field(key_field)?;
            b.emit(Instruction::PutArrayEl);
        }
        Ok(())
    }

    fn emit_capture_row_key_str(
        &self,
        unit: &mut UnitBuilders,
        arr_chain: &[String],
        idx_arg: u16,
        key_field: &str,
        cap_off: usize,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let csb = if is_patch { unit.p_csb } else { unit.m_csb };
            let cs_cv = b.capture_parent_local(self.k.cap_strs, "__pui_CAP_STRS", true, true)?;
            b.emit(Instruction::GetVarRef(cs_cv));
            b.emit(Instruction::GetLocal(csb));
            if cap_off > 0 {
                b.push_i32(cap_off as i32);
                b.emit(Instruction::Add);
            }
            b.emit(Instruction::GetArg(0));
            for f in arr_chain {
                b.get_field(f)?;
            }
            b.emit(Instruction::GetArg(idx_arg));
            b.emit(Instruction::GetArrayEl);
            b.get_field(key_field)?;
            b.push_str("")?;
            b.emit(Instruction::Add);
            b.emit(Instruction::PutArrayEl);
        }
        Ok(())
    }

    fn emit_capture_unit_arg_num(
        &self,
        unit: &mut UnitBuilders,
        idx_arg: u16,
        cap_off: usize,
    ) -> Result<(), String> {
        for is_patch in [false, true] {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let cnb = if is_patch { unit.p_cnb } else { unit.m_cnb };
            let cn_cv = b.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
            b.emit(Instruction::GetVarRef(cn_cv));
            b.emit(Instruction::GetLocal(cnb));
            if cap_off > 0 {
                b.push_i32(cap_off as i32);
                b.emit(Instruction::Add);
            }
            b.emit(Instruction::GetArg(idx_arg));
            b.emit(Instruction::PutArrayEl);
        }
        Ok(())
    }

    fn infer_handler_arg_scalar_kind(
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

    fn slice_uses_handler_event_arg(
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

    fn slice_uses_handler_local(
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
                    if matches!(h_env.args.get(&a), Some(BoundValue::HandlerLocal(_))) {
                        return true;
                    }
                }
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    if matches!(h_env.locals.get(&l), Some(BoundValue::HandlerLocal(_))) {
                        return true;
                    }
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    if matches!(h_env.closures.get(&cv), Some(BoundValue::HandlerLocal(_))) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn synthesize_handler_complex_args_fn(
        &mut self,
        unit: &mut UnitBuilders,
        mod_id: ModuleId,
        fn_id: FunctionId,
        arg_slices: &[Range<usize>],
        h_env: &mut ViewEnv,
    ) -> Result<(String, u16), String> {
        let val_slot = unit.alloc_val_slot();
        for is_patch in [false, true] {
            for ar in arg_slices {
                self.emit_expr_slice(unit, is_patch, mod_id, fn_id, ar.clone(), h_env)?;
            }
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let vb = if is_patch { unit.p_vb } else { unit.m_vb };
            b.emit(Instruction::ArrayFrom(arg_slices.len() as u16));
            let arr_t = b.alloc_local(None, false, false, TsTypeHint::Unknown)?;
            b.emit(Instruction::PutLocal(arr_t));
            Self::emit_write_vals_slot(b, self.k.vals, vb, val_slot, |b2| {
                b2.emit(Instruction::GetLocal(arr_t));
                Ok(())
            })?;
        }

        let fn_name = format!("__pui_hargs_u{}_{val_slot}", unit.unit_id);
        let mut hb = StackFnBuilder::new(Some(&fn_name));
        hb.add_param("inst", TsTypeHint::Number)?;
        let vals_cv = hb.capture_parent_local(self.k.vals, "__pui_VALS", true, true)?;
        let vb_cv = hb.capture_parent_local(self.k.val_base, "__pui_valBase", false, false)?;
        hb.emit(Instruction::GetVarRef(vals_cv));
        hb.emit(Instruction::GetVarRef(vb_cv));
        hb.emit(Instruction::GetArg(0));
        hb.emit(Instruction::Call(1));
        if val_slot > 0 {
            hb.push_i32(val_slot as i32);
            hb.emit(Instruction::Add);
        }
        hb.emit(Instruction::GetArrayEl);
        hb.emit(Instruction::Return);
        let uf = hb.finish("__pui_view.ts", self.schemas.clone())?;
        let loc =
            self.linker
                .bundle
                .alloc_local(Some(&fn_name), false, false, TsTypeHint::Unknown)?;
        let c = self.linker.bundle.add_child(uf)?;
        self.fn_inits.push((loc, c));
        Ok((fn_name, loc))
    }

    /// Synthesize central `__pui_aot_dispatch_event(hid, inst, evMask, a0, a1)` (`StackFnBuilder`)
    /// dispatching to hoisted ordinary handler functions!
    fn build_central_event_dispatcher(&mut self) -> Result<u16, String> {
        let mut b = StackFnBuilder::new(Some("__pui_aot_dispatch_event"));
        b.add_param("hid", TsTypeHint::Number)?;
        b.add_param("inst", TsTypeHint::Number)?;
        b.add_param("evMask", TsTypeHint::Number)?;
        b.add_param("a0", TsTypeHint::Unknown)?;
        b.add_param("a1", TsTypeHint::Unknown)?;

        let cnb_loc = b.alloc_local(Some("cnb"), false, false, TsTypeHint::Number)?;
        let csb_loc = b.alloc_local(Some("csb"), false, false, TsTypeHint::Number)?;
        let lnb_loc = b.alloc_local(Some("lnb"), false, false, TsTypeHint::Number)?;
        let lsb_loc = b.alloc_local(Some("lsb"), false, false, TsTypeHint::Number)?;

        for (fn_loc, fn_name, dst) in [
            (self.k.cap_num_base, "__pui_capNumBase", cnb_loc),
            (self.k.cap_str_base, "__pui_capStrBase", csb_loc),
            (self.k.loc_num_base, "__pui_locNumBase", lnb_loc),
            (self.k.loc_str_base, "__pui_locStrBase", lsb_loc),
        ] {
            let cv = b.capture_parent_local(fn_loc, fn_name, false, false)?;
            b.emit(Instruction::GetVarRef(cv));
            b.emit(Instruction::GetArg(1));
            b.emit(Instruction::Call(1));
            b.emit(Instruction::PutLocal(dst));
        }

        let groups = self.event_groups.clone();
        for grp in &groups {
            let next_grp = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.push_i32(grp.group_id);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, next_grp);

            for (arm_mask, (h_name, h_loc)) in &grp.arms {
                let next_arm = b.new_label();
                b.emit(Instruction::GetArg(2));
                b.push_i32(*arm_mask);
                b.emit(Instruction::BitAnd);
                b.push_i32(0);
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, next_arm);

                let h_cv = b.capture_parent_local(*h_loc, h_name, false, false)?;
                b.emit(Instruction::GetVarRef(h_cv));
                b.emit(Instruction::GetArg(1)); // `inst`
                b.emit(Instruction::GetLocal(cnb_loc));
                b.emit(Instruction::GetLocal(csb_loc));
                b.emit(Instruction::GetLocal(lnb_loc));
                b.emit(Instruction::GetLocal(lsb_loc));
                b.emit(Instruction::GetArg(3)); // `a0`
                b.emit(Instruction::GetArg(4)); // `a1`
                b.emit(Instruction::Call(7));
                b.emit(Instruction::Drop);

                b.bind_label(next_arm)?;
            }

            b.emit(Instruction::Undefined);
            b.emit(Instruction::Return);
            b.bind_label(next_grp)?;
        }

        b.emit(Instruction::Undefined);
        b.emit(Instruction::Return);
        let uf = b.finish("__pui_view.ts", self.schemas.clone())?;
        let loc = self.linker.bundle.alloc_local(
            Some("__pui_aot_dispatch_event"),
            false,
            false,
            TsTypeHint::Unknown,
        )?;
        let c = self.linker.bundle.add_child(uf)?;
        self.fn_inits.push((loc, c));
        Ok(loc)
    }

    // ========================================================================
    // `subscriptions(m, sub)` Lowering (`TreeBorrow`-Qualified!)
    // ========================================================================

    fn compile_subscriptions_fn(&mut self) -> Result<Option<u16>, String> {
        let Some(app) = self.prog.app.clone() else {
            return Ok(None);
        };
        let Some(ResolvedSymbol::Helper(sub_hid)) = app.subscriptions_sym else {
            return Ok(None);
        };
        let sub_helper = self.prog.helpers[sub_hid].clone();
        let mod_id = sub_helper.module_id;
        let fn_id = sub_helper.fn_id;

        // Rewrite `subscriptions(m, sub)` AND any per-page / slice subscription helper functions
        // it delegates to (passing `sub`), decoupling callbacks from `m` and compiling root/slice
        // transaction dispatches directly into `__pui_enqueue0` / `__pui_enqueueAotLens`!
        let mut site_counter = 1i32;
        let mut visited: BTreeSet<(ModuleId, FunctionId)> = BTreeSet::new();
        visited.insert((mod_id, fn_id));
        self.compile_sub_fn(
            mod_id,
            fn_id,
            sub_helper.span,
            Some("__pui_reconcile_subs"),
            Some(0),
            1,
            &[],
            &mut site_counter,
            &mut visited,
        )?;

        // Export `MakeClosure(sub_child_c)` into `subs_fn_local` on `bundle_fn`!
        let subs_fn_local = self.linker.bundle.alloc_local(
            Some("__pui_reconcile_subs"),
            false,
            false,
            TsTypeHint::Unknown,
        )?;
        let child_c_idx = self.prog.modules[mod_id].tree.functions[0]
            .constants
            .iter()
            .position(|c| matches!(c, IrConstant::Child(fid) if *fid == fn_id))
            .ok_or_else(|| "subscriptions function not a direct child of module root".to_owned())?
            as u32;

        let out_cv = bind_bundle_local_in_module_fn(
            self.prog,
            &mut self.extra_closures,
            mod_id,
            0,
            subs_fn_local,
            "__pui_reconcile_subs",
        )?;
        Self::insert_into_module_root_body(
            &mut self.prog.modules[mod_id].tree.functions[0],
            vec![
                crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::MakeClosure(child_c_idx),
                    pc_site: None,
                },
                crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutVarRef(out_cv)),
                    pc_site: None,
                },
            ],
        )?;

        Ok(Some(subs_fn_local))
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_sub_fn(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        span: Span,
        fn_name_override: Option<&str>,
        model_param_idx: Option<u16>,
        sub_param_idx: u16,
        prefix_chain: &[String],
        site_counter: &mut i32,
        visited: &mut BTreeSet<(ModuleId, FunctionId)>,
    ) -> Result<(), String> {
        let slice_ty_opt = model_param_idx.and_then(|_| {
            if prefix_chain.is_empty() {
                Some(self.root_ty.clone())
            } else {
                self.layout.resolve_field_chain(&self.root_ty, prefix_chain)
            }
        });

        let registered_name = {
            let tree = &mut self.prog.modules[mod_id].tree;
            let name = if let Some(ov) = fn_name_override {
                let nid = tree.names.intern(ov);
                tree.functions[fn_id].function_name = Some(nid);
                ov.to_owned()
            } else if let Some(existing) = tree.functions[fn_id].function_name {
                tree.names.name(existing).to_owned()
            } else {
                let synth = format!("__pui_subh_{mod_id}_{fn_id}");
                let nid = tree.names.intern(&synth);
                tree.functions[fn_id].function_name = Some(nid);
                synth
            };
            if let (Some(mp), Some(sty)) = (model_param_idx, &slice_ty_opt)
                && usize::from(mp) < tree.functions[fn_id].ts_param_hints.len()
            {
                tree.functions[fn_id].ts_param_hints[usize::from(mp)] =
                    self.layout.ts_hint_for(sty);
            }
            name
        };

        if let (Some(0), Some(sty)) = (model_param_idx, &slice_ty_opt) {
            let _ = lower_for_of_model_arrays_in_fn(self.prog, self.layout, mod_id, fn_id, sty)?;
        }

        // Rewrite every `sub.<method>(...)` call AND recursively compile any helper function called with `sub`!
        let mut cursor = 0usize;
        while cursor < self.prog.modules[mod_id].tree.functions[fn_id].ops.len() {
            if let Some(next_c) = self.try_rewrite_sub_call_in_place(
                mod_id,
                fn_id,
                cursor,
                model_param_idx,
                sub_param_idx,
                prefix_chain,
                site_counter,
            )? {
                cursor = next_c;
                continue;
            }
            if let Some(next_c) = self.try_rewrite_sub_helper_call_in_place(
                mod_id,
                fn_id,
                cursor,
                model_param_idx,
                sub_param_idx,
                prefix_chain,
                site_counter,
                visited,
            )? {
                cursor = next_c;
                continue;
            }
            cursor += 1;
        }

        // Decouple any remaining child closures inside `functions[fn_id]` from `Arg(0)` (`m`)!
        if model_param_idx == Some(0) {
            decouple_tx_fx_callbacks_from_param0(
                self.prog,
                &mut self.extra_closures,
                self.linker,
                &mut self.next_unit_id,
                mod_id,
                fn_id,
            )?;
            if slice_ty_opt.as_ref().is_some_and(ModelType::is_linear_heap) {
                self.obligations
                    .push((registered_name, mod_id, span, false));
            }
        }
        Ok(())
    }

    fn insert_into_module_root_body(
        root_fn: &mut crate::engine::compiler::model::ir::function::FunctionIr,
        ops_to_insert: Vec<crate::engine::compiler::model::ir::SpannedIrOp>,
    ) -> Result<(), String> {
        let orig_body_pc = match (
            root_fn.ops.first().map(|s| &s.op),
            root_fn.ops.get(1).map(|s| &s.op),
        ) {
            (
                Some(IrOp::Bytecode(Instruction::PushThis)),
                Some(IrOp::Bytecode(Instruction::IfFalse(t))),
            ) => Some(*t as usize),
            _ => None,
        };
        let insert_at = Self::module_root_body_insert_pos(&root_fn.ops);
        let anchor_to_inserted = orig_body_pc.is_some_and(|bp| insert_at == bp);
        ForwardIrBuilder::replace_range_once(
            root_fn,
            insert_at..insert_at,
            ops_to_insert,
            anchor_to_inserted,
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn module_root_body_insert_pos(
        ops: &[crate::engine::compiler::model::ir::SpannedIrOp],
    ) -> usize {
        let mut end = ops.len();
        while end > 0
            && matches!(
                ops[end - 1].op,
                IrOp::LeaveScope(_) | IrOp::EnterScope(_) | IrOp::UiMark(_)
            )
        {
            end -= 1;
        }
        if end >= 1 && matches!(ops[end - 1].op, IrOp::Bytecode(Instruction::Return)) {
            let mut before_ret = end - 1;
            while before_ret > 0
                && matches!(
                    ops[before_ret - 1].op,
                    IrOp::LeaveScope(_) | IrOp::EnterScope(_) | IrOp::UiMark(_)
                )
            {
                before_ret -= 1;
            }
            if before_ret >= 1
                && matches!(
                    ops[before_ret - 1].op,
                    IrOp::Bytecode(Instruction::Undefined)
                )
            {
                return before_ret - 1;
            }
            return end - 1;
        }
        end
    }

    fn is_param_read_op(
        tree: &crate::engine::compiler::FunctionTree<'_>,
        fn_id: FunctionId,
        op: &IrOp,
        param_idx: u16,
    ) -> bool {
        let func = &tree.functions[fn_id];
        match *op {
            IrOp::Bytecode(Instruction::GetArg(a)) if a == param_idx => true,
            IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                let p_name = func
                    .parameters
                    .get(usize::from(param_idx))
                    .and_then(|n| *n)
                    .map(|nid| tree.names.name(nid));
                p_name.is_some_and(|pn| {
                    func.bindings.iter().any(|b| {
                        b.storage == BindingStorage::Local(l) && tree.names.name(b.name) == pn
                    })
                })
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_rewrite_sub_helper_call_in_place(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        model_param_idx: Option<u16>,
        sub_param_idx: u16,
        prefix_chain: &[String],
        site_counter: &mut i32,
        visited: &mut BTreeSet<(ModuleId, FunctionId)>,
    ) -> Result<Option<usize>, String> {
        let Some(hid) = ({
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            match ops[cursor].op {
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    match self.prog.resolve_fn_closure_symbol(mod_id, fn_id, cv) {
                        Some(ResolvedSymbol::Helper(h)) => Some(h),
                        _ => None,
                    }
                }
                _ => None,
            }
        }) else {
            return Ok(None);
        };

        let (call_pc, arg_slices) = {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            let mut found = None;
            for cand in (cursor + 1)..ops.len() {
                if let IrOp::Bytecode(Instruction::Call(ac_u16)) = ops[cand].op
                    && ac_u16 >= 1
                    && let Some(slices) =
                        split_balanced_arg_slices(ops, (cursor + 1)..cand, usize::from(ac_u16))
                {
                    found = Some((cand, slices));
                    break;
                }
            }
            let Some(f) = found else {
                return Ok(None);
            };
            f
        };

        // Check whether any argument passes `sub` (`Arg(sub_param_idx)`).
        let mut child_sub_param: Option<u16> = None;
        let mut child_model_param: Option<u16> = None;
        let mut child_prefix: Vec<String> = prefix_chain.to_vec();
        {
            let tree = &self.prog.modules[mod_id].tree;
            let func = &tree.functions[fn_id];
            for (ai, slice) in arg_slices.iter().enumerate() {
                let mut trimmed = slice.clone();
                while trimmed.start < trimmed.end
                    && matches!(func.ops[trimmed.start].op, IrOp::UiMark(_))
                {
                    trimmed.start += 1;
                }
                while trimmed.end > trimmed.start
                    && matches!(func.ops[trimmed.end - 1].op, IrOp::UiMark(_))
                {
                    trimmed.end -= 1;
                }
                if trimmed.len() == 1
                    && Self::is_param_read_op(
                        tree,
                        fn_id,
                        &func.ops[trimmed.start].op,
                        sub_param_idx,
                    )
                {
                    child_sub_param = Some(ai as u16);
                } else if let Some(mp) = model_param_idx
                    && !trimmed.is_empty()
                    && Self::is_param_read_op(tree, fn_id, &func.ops[trimmed.start].op, mp)
                {
                    let mut chain = Vec::new();
                    let mut ok = true;
                    for p in (trimmed.start + 1)..trimmed.end {
                        match func.ops[p].op {
                            IrOp::UiMark(_) => {}
                            IrOp::Bytecode(Instruction::GetField(kc)) => {
                                if let Some(fnm) = ir_const_string(func, kc) {
                                    chain.push(fnm);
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
                    if ok && child_model_param.is_none() {
                        child_model_param = Some(ai as u16);
                        child_prefix = prefix_chain.to_vec();
                        child_prefix.extend(chain);
                    }
                }
            }
        }

        let Some(c_sub_idx) = child_sub_param else {
            return Ok(None);
        };

        let h = self.prog.helpers[hid].clone();
        if visited.insert((h.module_id, h.fn_id)) {
            self.compile_sub_fn(
                h.module_id,
                h.fn_id,
                h.span,
                None,
                child_model_param,
                c_sub_idx,
                &child_prefix,
                site_counter,
                visited,
            )?;
        }
        Ok(Some(call_pc + 1))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_rewrite_sub_call_in_place(
        &mut self,
        mod_id: ModuleId,
        fn_id: FunctionId,
        cursor: usize,
        model_param_idx: Option<u16>,
        sub_param_idx: u16,
        prefix_chain: &[String],
        site_counter: &mut i32,
    ) -> Result<Option<usize>, String> {
        // Match `GetArg(sub_param_idx)|GetLocal(sub_loc); GetField2(method_c); <args>; CallMethod(argc)`
        let sub_method = {
            let tree = &self.prog.modules[mod_id].tree;
            let func = &tree.functions[fn_id];
            let ops = &func.ops;
            if cursor + 2 >= ops.len() {
                return Ok(None);
            }
            if !Self::is_param_read_op(tree, fn_id, &ops[cursor].op, sub_param_idx) {
                return Ok(None);
            }
            let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op else {
                return Ok(None);
            };
            let Some(mname) = ir_const_string(func, kc) else {
                return Ok(None);
            };
            if !matches!(
                mname.as_str(),
                "every" | "after" | "frame" | "button" | "listen" | "task"
            ) {
                return Ok(None);
            }
            mname
        };

        let (call_pc, argc, arg_slices) = {
            let ops = &self.prog.modules[mod_id].tree.functions[fn_id].ops;
            let mut found = None;
            for cand in (cursor + 2)..ops.len() {
                if let IrOp::Bytecode(Instruction::CallMethod(ac_u16)) = ops[cand].op
                    && ac_u16 >= 1
                    && let Some(slices) =
                        split_balanced_arg_slices(ops, (cursor + 2)..cand, usize::from(ac_u16))
                {
                    found = Some((cand, usize::from(ac_u16), slices));
                    break;
                }
            }
            let Some(f) = found else {
                return Ok(None);
            };
            f
        };

        let handler_arg_idx = match sub_method.as_str() {
            "frame" => 0,
            "every" | "after" | "button" | "listen" | "task" => 1,
            _ => return Ok(None),
        };
        if handler_arg_idx >= argc {
            return Ok(None);
        }

        // Neutralize any capture of `Arg(0)` (`m`) inside the callback `MakeClosure(cb_c)`!
        // Because inside `sub.*( ..., (ev) => myTx(m, ...) )`, `m` is ONLY passed as `arg 0` (`TxTarget`)
        // to `myTx(m, ...)` (which `runtime.ts`'s `tx` callable ignores when `m` is not a `Focus` proxy -> root `lens = []`!).
        // Replacing `GetVarRef(m_cv)` inside `cb_fn_id` with `Null` (when used as `arg 0` of `tx(...)`)
        // and hoisting any `m.scalarField` reads into `bundle_fn` locals updated right before `__pui_sub*`
        // removes ALL captures of `Arg(0)` from `cb_fn_id` -> `granted_tree_borrow = true`!!
        let cb_range = self.trim_ir_range(mod_id, fn_id, arg_slices[handler_arg_idx].clone());
        let mut pre_capture_ops: Vec<crate::engine::compiler::model::ir::SpannedIrOp> = Vec::new();
        let site_id = *site_counter;
        *site_counter += 1;
        let mut hoisted_cb_cv: Option<u16> = None;
        {
            let cb_fid_opt = {
                let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                if cb_range.len() == 1
                    && let IrOp::MakeClosure(mc) = func.ops[cb_range.start].op
                    && let Some(IrConstant::Child(cfid)) = func.constants.get(mc as usize)
                {
                    Some(*cfid)
                } else {
                    None
                }
            };
            if let Some(cb_fid) = cb_fid_opt {
                if let Some(mp) = model_param_idx {
                    self.decouple_sub_callback_from_param(
                        mod_id,
                        fn_id,
                        cb_fid,
                        mp,
                        prefix_chain,
                        &mut pre_capture_ops,
                    )?;
                }
                hoisted_cb_cv =
                    self.try_hoist_capture_free_sub_callback(mod_id, fn_id, cb_fid, site_id)?;
            }
        }

        let (k_loc, k_name) = match sub_method.as_str() {
            "every" => (self.k.sub_every, "__pui_subEvery"),
            "after" => (self.k.sub_after, "__pui_subAfter"),
            "frame" => (self.k.sub_frame, "__pui_subFrame"),
            "button" => (self.k.sub_button, "__pui_subButton"),
            "listen" => (self.k.sub_listen, "__pui_subListen"),
            "task" => (self.k.sub_task, "__pui_subTask"),
            _ => unreachable!(),
        };
        let sub_fn_cv = bind_bundle_local_in_module_fn(
            self.prog,
            &mut self.extra_closures,
            mod_id,
            fn_id,
            k_loc,
            k_name,
        )?;

        let mut rep = pre_capture_ops;
        rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(sub_fn_cv)),
            pc_site: None,
        });
        rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PushI32(site_id)),
            pc_site: None,
        });

        // Push non-options arguments, then unpack optional `options` (`{ key?, restartOn?, on? }`)
        let opts_idx = handler_arg_idx + 1;
        for (ai, arg_slice) in arg_slices.iter().enumerate().take(handler_arg_idx + 1) {
            if ai == handler_arg_idx
                && let Some(h_cv) = hoisted_cb_cv
            {
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(h_cv)),
                    pc_site: None,
                });
                continue;
            }
            let base = rep.len();
            for p in arg_slice.clone() {
                let mut c = crate::engine::compiler::ui::emitter::clone_spanned_ir_op(
                    &self.prog.modules[mod_id].tree.functions[fn_id].ops[p],
                );
                if let IrOp::Bytecode(ref mut insn) = c.op
                    && let Some(t) = instruction_jump_target_mut(insn)
                {
                    let old_t = *t as usize;
                    if old_t >= arg_slices[ai].start && old_t <= arg_slices[ai].end {
                        *t = (base + (old_t - arg_slices[ai].start)) as u32;
                    }
                }
                rep.push(c);
            }
        }

        let mut call_argc = (2 + handler_arg_idx) as u16;
        if opts_idx < argc {
            let opts_tmp = {
                let tree = &mut self.prog.modules[mod_id].tree;
                let tmp_nid = tree.names.intern("__pui_tmp");
                let func = &mut tree.functions[fn_id];
                let l =
                    u16::try_from(func.locals.len()).map_err(|_| "IR local overflow".to_owned())?;
                func.locals.push(tmp_nid);
                l
            };
            let base = rep.len();
            for p in arg_slices[opts_idx].clone() {
                let mut c = crate::engine::compiler::ui::emitter::clone_spanned_ir_op(
                    &self.prog.modules[mod_id].tree.functions[fn_id].ops[p],
                );
                if let IrOp::Bytecode(ref mut insn) = c.op
                    && let Some(t) = instruction_jump_target_mut(insn)
                {
                    let old_t = *t as usize;
                    if old_t >= arg_slices[opts_idx].start && old_t <= arg_slices[opts_idx].end {
                        *t = (base + (old_t - arg_slices[opts_idx].start)) as u32;
                    }
                }
                rep.push(c);
            }
            rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(opts_tmp)),
                pc_site: None,
            });

            let key_c = ensure_ir_string_const(
                &mut self.prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("key"),
            )
            .map_err(|e| e.to_string())?;
            let restart_c = ensure_ir_string_const(
                &mut self.prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("restartOn"),
            )
            .map_err(|e| e.to_string())?;
            let on_c = ensure_ir_string_const(
                &mut self.prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("on"),
            )
            .map_err(|e| e.to_string())?;

            match sub_method.as_str() {
                "after" | "task" => {
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(opts_tmp)),
                        pc_site: None,
                    });
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(restart_c)),
                        pc_site: None,
                    });
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(opts_tmp)),
                        pc_site: None,
                    });
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(key_c)),
                        pc_site: None,
                    });
                    call_argc += 2;
                }
                "button" => {
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(opts_tmp)),
                        pc_site: None,
                    });
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(on_c)),
                        pc_site: None,
                    });
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(opts_tmp)),
                        pc_site: None,
                    });
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(key_c)),
                        pc_site: None,
                    });
                    call_argc += 2;
                }
                _ => {
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(opts_tmp)),
                        pc_site: None,
                    });
                    rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(key_c)),
                        pc_site: None,
                    });
                    call_argc += 1;
                }
            }
        }

        rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(call_argc)),
            pc_site: None,
        });

        let new_len = rep.len();
        ForwardIrBuilder::replace_range_once(
            &mut self.prog.modules[mod_id].tree.functions[fn_id],
            cursor..(call_pc + 1),
            rep,
            false,
        )
        .map_err(|e| e.to_string())?;
        Ok(Some(cursor + new_len))
    }

    /// Remove any capture of `sub_fn_id`'s model parameter `model_param_idx` (`m` or slice `sw`)
    /// from `cb_fid` so `sub_fn_id` has ZERO closures capturing `Arg(model_param_idx)` (`TreeBorrow`)!
    /// Also compiles root & slice transaction calls (`tx(m[.f0...], ...args)`) directly into
    /// `__pui_enqueue0` / `__pui_enqueueAotLens` with registered `LensKind::StructPath` lenses.
    fn decouple_sub_callback_from_param(
        &mut self,
        mod_id: ModuleId,
        sub_fn_id: FunctionId,
        cb_fid: FunctionId,
        model_param_idx: u16,
        prefix_chain: &[String],
        pre_capture_ops: &mut Vec<crate::engine::compiler::model::ir::SpannedIrOp>,
    ) -> Result<(), String> {
        // Identify which local/arg of `sub_fn_id` is parameter `model_param_idx`
        let mp_local_in_sub = {
            let tree = &self.prog.modules[mod_id].tree;
            let sfunc = &tree.functions[sub_fn_id];
            let mp_name = sfunc
                .parameters
                .get(usize::from(model_param_idx))
                .and_then(|n| *n)
                .map(|nid| tree.names.name(nid));
            mp_name.and_then(|pn| {
                sfunc.bindings.iter().find_map(|b| match b.storage {
                    BindingStorage::Local(l) if tree.names.name(b.name) == pn => Some(l),
                    _ => None,
                })
            })
        };

        // Find closure variable index `m_cv` on `cb_fid` that captures `ParentArgument(mp)` or `ParentLocal(mp_local)`!
        let m_cv_opt = self.prog.modules[mod_id].tree.functions[cb_fid]
            .closure_variables
            .iter()
            .position(|cv| match cv.source {
                ClosureSource::ParentArgument(a) if a == model_param_idx => true,
                ClosureSource::ParentLocal(l) => Some(l) == mp_local_in_sub,
                _ => false,
            })
            .map(|i| i as u16);

        let Some(m_cv) = m_cv_opt else {
            return Ok(());
        };

        // Pass 1: Rewrite every `myTx(m[.f0...fk], ...args)` inside `cb_fid` into direct AOT
        // `__pui_enqueue0(tx_id)` or `__pui_enqueueAotLens(tx_id, lens_id, ...args)`!
        // This handles BOTH root txs and slice txs (e.g., `stepStopwatch(m.stopwatch, dt)` or
        // `stepStopwatch(sw, dt)` inside a slice subscription helper), with zero `Model` escape!
        let mut c = 0usize;
        while c < self.prog.modules[mod_id].tree.functions[cb_fid].ops.len() {
            let tx_idx_opt = {
                let ops = &self.prog.modules[mod_id].tree.functions[cb_fid].ops;
                match ops[c].op {
                    IrOp::Bytecode(
                        Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                    ) => match self.prog.resolve_fn_closure_symbol(mod_id, cb_fid, cv) {
                        Some(ResolvedSymbol::Tx(tid)) => Some(tid),
                        _ => None,
                    },
                    _ => None,
                }
            };
            let Some(tx_idx) = tx_idx_opt else {
                c += 1;
                continue;
            };

            let call_match = {
                let func = &self.prog.modules[mod_id].tree.functions[cb_fid];
                let ops = &func.ops;
                let mut found = None;
                for cand in (c + 1)..ops.len() {
                    if let IrOp::Bytecode(Instruction::Call(ac_u16)) = ops[cand].op
                        && ac_u16 >= 1
                        && let Some(slices) =
                            split_balanced_arg_slices(ops, (c + 1)..cand, usize::from(ac_u16))
                    {
                        found = Some((cand, usize::from(ac_u16), slices));
                        break;
                    }
                }
                found
            };
            let Some((call_pc, argc, arg_slices)) = call_match else {
                c += 1;
                continue;
            };

            // Verify `arg_slices[0]` is `GetVarRef(m_cv); GetField(f0)...`
            let target_fields_opt = {
                let func = &self.prog.modules[mod_id].tree.functions[cb_fid];
                let mut r0 = arg_slices[0].clone();
                while r0.start < r0.end && matches!(func.ops[r0.start].op, IrOp::UiMark(_)) {
                    r0.start += 1;
                }
                while r0.end > r0.start && matches!(func.ops[r0.end - 1].op, IrOp::UiMark(_)) {
                    r0.end -= 1;
                }
                if !r0.is_empty()
                    && matches!(
                        func.ops[r0.start].op,
                        IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv))
                            if cv == m_cv
                    )
                {
                    let mut fields = Vec::new();
                    let mut ok = true;
                    for p in (r0.start + 1)..r0.end {
                        match func.ops[p].op {
                            IrOp::UiMark(_) => {}
                            IrOp::Bytecode(Instruction::GetField(kc)) => {
                                if let Some(fnm) = ir_const_string(func, kc) {
                                    fields.push(fnm);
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
                    ok.then_some(fields)
                } else {
                    None
                }
            };
            let Some(target_fields) = target_fields_opt else {
                c += 1;
                continue;
            };

            let mut full_chain = prefix_chain.to_vec();
            full_chain.extend(target_fields);
            let lens_id: u16 = if full_chain.is_empty() {
                0
            } else {
                let slice_ty = self
                    .layout
                    .resolve_field_chain(&self.root_ty, &full_chain)
                    .unwrap_or_else(|| self.root_ty.clone());
                self.lenses
                    .intern(LensKind::StructPath(full_chain), slice_ty)
            };
            let tx_id = self.prog.txs[tx_idx].tx_id;

            let mut rep = Vec::new();
            if argc == 1 && lens_id == 0 {
                let eq0_cv = bind_bundle_local_in_module_fn(
                    self.prog,
                    &mut self.extra_closures,
                    mod_id,
                    cb_fid,
                    self.k.enqueue0,
                    "__pui_enqueue0",
                )?;
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(eq0_cv)),
                    pc_site: None,
                });
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(i32::from(tx_id))),
                    pc_site: None,
                });
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(1)),
                    pc_site: None,
                });
            } else {
                let eql_cv = bind_bundle_local_in_module_fn(
                    self.prog,
                    &mut self.extra_closures,
                    mod_id,
                    cb_fid,
                    self.k.enqueue_aot_lens,
                    "__pui_enqueueAotLens",
                )?;
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(eql_cv)),
                    pc_site: None,
                });
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(i32::from(tx_id))),
                    pc_site: None,
                });
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(i32::from(lens_id))),
                    pc_site: None,
                });
                for arg_slice in arg_slices.iter().skip(1) {
                    let base = rep.len();
                    for p in arg_slice.clone() {
                        let mut op_c = crate::engine::compiler::ui::emitter::clone_spanned_ir_op(
                            &self.prog.modules[mod_id].tree.functions[cb_fid].ops[p],
                        );
                        if let IrOp::Bytecode(ref mut insn) = op_c.op
                            && let Some(t) = instruction_jump_target_mut(insn)
                        {
                            let old_t = *t as usize;
                            if old_t >= arg_slice.start && old_t <= arg_slice.end {
                                *t = (base + (old_t - arg_slice.start)) as u32;
                            }
                        }
                        rep.push(op_c);
                    }
                }
                rep.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call((argc + 1) as u16)),
                    pc_site: None,
                });
            }

            let new_len = rep.len();
            ForwardIrBuilder::replace_range_once(
                &mut self.prog.modules[mod_id].tree.functions[cb_fid],
                c..(call_pc + 1),
                rep,
                false,
            )
            .map_err(|e| e.to_string())?;
            c += new_len;
        }

        // Pass 2: Replace any remaining `GetVarRef(m_cv); GetField(f0); ...` scalar reads inside `cb_fid`
        // with a pre-captured `bundle_fn` scalar local, and any standalone `GetVarRef(m_cv)` with `Null`!
        let mut idx = 0usize;
        while idx < self.prog.modules[mod_id].tree.functions[cb_fid].ops.len() {
            let is_m_read = matches!(
                self.prog.modules[mod_id].tree.functions[cb_fid].ops[idx].op,
                IrOp::Bytecode(Instruction::GetVarRef(c) | Instruction::GetVarRefCheck(c)) if c == m_cv
            );
            if !is_m_read {
                idx += 1;
                continue;
            }

            // Check if followed by `GetField(k0); ...`
            let mut field_names = Vec::new();
            let mut p = idx + 1;
            while p < self.prog.modules[mod_id].tree.functions[cb_fid].ops.len() {
                if let IrOp::Bytecode(Instruction::GetField(kc)) =
                    self.prog.modules[mod_id].tree.functions[cb_fid].ops[p].op
                    && let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[cb_fid], kc)
                {
                    field_names.push(fnm);
                    p += 1;
                } else {
                    break;
                }
            }

            if field_names.is_empty() {
                // Standalone `m` -> replace with `Null`!
                self.prog.modules[mod_id].tree.functions[cb_fid].ops[idx].op =
                    IrOp::Bytecode(Instruction::Null);
                idx += 1;
            } else {
                // Pre-capture `m.f0...` into a `bundle_fn` scalar local inside `sub_fn_id`!
                let cap_name = format!("__pui_subcap_{}", self.next_unit_id);
                self.next_unit_id += 1;
                let cap_bundle_loc = self.linker.bundle.alloc_local(
                    Some(&cap_name),
                    false,
                    false,
                    TsTypeHint::Unknown,
                )?;
                let sub_cap_cv = bind_bundle_local_in_module_fn(
                    self.prog,
                    &mut self.extra_closures,
                    mod_id,
                    sub_fn_id,
                    cap_bundle_loc,
                    &cap_name,
                )?;
                let cb_cap_cv = bind_bundle_local_in_module_fn(
                    self.prog,
                    &mut self.extra_closures,
                    mod_id,
                    cb_fid,
                    cap_bundle_loc,
                    &cap_name,
                )?;

                pre_capture_ops.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(model_param_idx)),
                    pc_site: None,
                });
                for fnm in &field_names {
                    let fc = ensure_ir_string_const(
                        &mut self.prog.modules[mod_id].tree.functions[sub_fn_id],
                        JsString::try_from_utf8(fnm).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
                    pre_capture_ops.push(crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(fc)),
                        pc_site: None,
                    });
                }
                pre_capture_ops.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutVarRef(sub_cap_cv)),
                    pc_site: None,
                });

                ForwardIrBuilder::replace_range_once(
                    &mut self.prog.modules[mod_id].tree.functions[cb_fid],
                    idx..p,
                    vec![crate::engine::compiler::model::ir::SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetVarRef(cb_cap_cv)),
                        pc_site: None,
                    }],
                    false,
                )
                .map_err(|e| e.to_string())?;
                idx += 1;
            }
        }

        // Finally, redirect `cb_fid.closure_variables[m_cv]` away from `Arg(model_param_idx)` of `sub_fn_id`
        // to a dummy `bundle_fn` local so `register/perceus.rs` sees ZERO closure capture of `sub_fn_id`'s model param!
        let dummy_loc = self.last_mounted_inst_local;
        let root_dummy_cv = {
            let entries = self.extra_closures.entry(mod_id).or_default();
            if let Some(&(ecv, _)) = entries.iter().find(|(_, t)| {
                matches!(
                    t,
                    ModuleClosureTarget::BundleLocal { local, .. } if *local == dummy_loc
                )
            }) {
                ecv
            } else {
                let tree = &mut self.prog.modules[mod_id].tree;
                let nc = ensure_ir_string_const(
                    &mut tree.functions[0],
                    JsString::from_static("__pui_dummy"),
                )
                .map_err(|e| e.to_string())?;
                let rcv = tree.functions[0].closure_variables.len() as u16;
                tree.functions[0].closure_variables.push(
                    crate::engine::code::function::metadata::ClosureVariable {
                        source: ClosureSource::ModuleImport,
                        name:
                            crate::engine::code::function::metadata::ClosureVariableName::Constant(
                                nc,
                            ),
                        is_lexical: false,
                        is_const: false,
                        kind: crate::engine::code::function::metadata::ClosureVariableKind::Normal,
                    },
                );
                entries.push((
                    rcv,
                    ModuleClosureTarget::BundleLocal {
                        local: dummy_loc,
                        is_lexical: false,
                    },
                ));
                rcv
            }
        };
        let sub_relay_cv =
            crate::engine::compiler::ui::emitter::ensure_closure_relay_from_module_root(
                &mut self.prog.modules[mod_id].tree,
                sub_fn_id,
                root_dummy_cv,
                "__pui_dummy",
            )
            .map_err(|e| e.to_string())?;
        self.prog.modules[mod_id].tree.functions[cb_fid].closure_variables[usize::from(m_cv)]
            .source = ClosureSource::ParentClosure(sub_relay_cv);
        let _ = mp_local_in_sub;

        Ok(())
    }

    /// Hoist a capture-free `subscriptions` callback (`() => stepApp(m)`) to module initialization
    /// so `subscriptions(m, sub)` allocates zero `JSFunction` closures on steady-state frames!
    fn try_hoist_capture_free_sub_callback(
        &mut self,
        mod_id: ModuleId,
        sub_fn_id: FunctionId,
        cb_fid: FunctionId,
        site_id: i32,
    ) -> Result<Option<u16>, String> {
        let root_parent_link = {
            let tree = &self.prog.modules[mod_id].tree;
            let Some(p) = tree.functions[sub_fn_id].parent else {
                return Ok(None);
            };
            if p.function != 0 {
                return Ok(None);
            }
            if tree.functions[cb_fid]
                .constants
                .iter()
                .any(|c| matches!(c, IrConstant::Child(_)))
            {
                return Ok(None);
            }
            p
        };

        // Verify every closure variable on `cb_fid` relays purely from module root `0` (zero `sub_fn_id` locals/args!)
        let mapped_root_cvs: Vec<u16> = {
            let tree = &self.prog.modules[mod_id].tree;
            let sub_cvs = &tree.functions[sub_fn_id].closure_variables;
            let mut out = Vec::with_capacity(tree.functions[cb_fid].closure_variables.len());
            for cv in &tree.functions[cb_fid].closure_variables {
                match cv.source {
                    ClosureSource::ParentClosure(p_cv) => {
                        let Some(parent_var) = sub_cvs.get(usize::from(p_cv)) else {
                            return Ok(None);
                        };
                        match parent_var.source {
                            ClosureSource::ParentClosure(root_cv) => out.push(root_cv),
                            _ => return Ok(None),
                        }
                    }
                    _ => return Ok(None),
                }
            }
            out
        };

        // Ensure `cb_fid` is referenced at most once in `sub_fn_id.constants`
        {
            let sub_fn = &self.prog.modules[mod_id].tree.functions[sub_fn_id];
            let refs = sub_fn
                .constants
                .iter()
                .filter(|c| matches!(c, IrConstant::Child(cf) if *cf == cb_fid))
                .count();
            if refs != 1 {
                return Ok(None);
            }
        }

        let cb_name = format!("__pui_sub_cb_m{mod_id}_s{site_id}");
        let cb_bundle_loc =
            self.linker
                .bundle
                .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let sub_cb_cv = bind_bundle_local_in_module_fn(
            self.prog,
            &mut self.extra_closures,
            mod_id,
            sub_fn_id,
            cb_bundle_loc,
            &cb_name,
        )?;

        // Fast specialization: if `cb_fid` is a 0-extra-arg root `tx(m)` dispatch `() => stepTx(m)`,
        // synthesize a 4-instruction `() => __pui_enqueue0(tx_id)` directly on `bundle` so steady-state
        // `sub.frame` / `sub.every` ticks skip both the arrow wrapper and `__pui_txAot0` phase check!
        let direct_zero_arg_tx_id: Option<u16> = {
            let core_ops: Vec<&IrOp> = self.prog.modules[mod_id].tree.functions[cb_fid]
                .ops
                .iter()
                .map(|s| &s.op)
                .filter(|op| {
                    !matches!(
                        op,
                        IrOp::UiMark(_)
                            | IrOp::EnterScope(_)
                            | IrOp::LeaveScope(_)
                            | IrOp::ParameterInitializationEnd
                            | IrOp::Bytecode(Instruction::SetLocalUninitialized(_))
                    )
                })
                .collect();
            let called_cv = match core_ops.as_slice() {
                [
                    IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)),
                    IrOp::Bytecode(Instruction::Undefined),
                    IrOp::Bytecode(Instruction::Call(1)),
                    IrOp::Bytecode(Instruction::Return),
                ]
                | [
                    IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)),
                    IrOp::Bytecode(Instruction::Undefined),
                    IrOp::Bytecode(Instruction::Call(1)),
                    IrOp::Bytecode(Instruction::Drop),
                    IrOp::Bytecode(Instruction::Undefined),
                    IrOp::Bytecode(Instruction::Return),
                ] => Some(*cv),
                _ => None,
            };
            if let Some(cv_i) = called_cv
                && let Some(&root_cv) = mapped_root_cvs.get(usize::from(cv_i))
                && let Some(ResolvedSymbol::Tx(tx_idx)) =
                    self.prog.resolve_fn_closure_symbol(mod_id, 0, root_cv)
                && let Some(ltx) = self.prog.txs.get(tx_idx)
                && self.prog.modules[ltx.module_id]
                    .tree
                    .functions
                    .get(ltx.body_fn_id)
                    .is_some_and(|f| f.parameters.len() <= 1)
            {
                Some(ltx.tx_id)
            } else {
                None
            }
        };

        if let Some(tx_id) = direct_zero_arg_tx_id {
            for c in &mut self.prog.modules[mod_id].tree.functions[sub_fn_id].constants {
                if matches!(c, IrConstant::Child(cf) if *cf == cb_fid) {
                    *c = IrConstant::Primitive(PrimitiveValue::Int(0));
                }
            }
            let mut fb = StackFnBuilder::new(Some(&cb_name));
            let eq_cv = fb.capture_parent_local(self.k.enqueue0, "__pui_enqueue0", false, false)?;
            fb.emit(Instruction::GetVarRef(eq_cv));
            fb.push_i32(i32::from(tx_id));
            fb.emit(Instruction::Call(1));
            fb.emit(Instruction::Return);
            let fuf = fb.finish("__pui_subs.ts", None)?;
            let fc = self.linker.bundle.add_child(fuf)?;
            self.fn_inits.push((cb_bundle_loc, fc));
            return Ok(Some(sub_cb_cv));
        }

        let root_cb_cv = bind_bundle_local_in_module_fn(
            self.prog,
            &mut self.extra_closures,
            mod_id,
            0,
            cb_bundle_loc,
            &cb_name,
        )?;

        let tree = &mut self.prog.modules[mod_id].tree;
        for c in &mut tree.functions[sub_fn_id].constants {
            if matches!(c, IrConstant::Child(cf) if *cf == cb_fid) {
                *c = IrConstant::Primitive(PrimitiveValue::Int(0));
            }
        }
        for (cv, root_cv) in tree.functions[cb_fid]
            .closure_variables
            .iter_mut()
            .zip(mapped_root_cvs)
        {
            cv.source = ClosureSource::ParentClosure(root_cv);
        }
        tree.functions[cb_fid].parent = Some(root_parent_link);
        tree.functions[cb_fid].closure_index = None;

        let root_mc = u32::try_from(tree.functions[0].constants.len())
            .map_err(|_| "IR constant pool overflow".to_owned())?;
        tree.functions[0].constants.push(IrConstant::Child(cb_fid));

        // Insert `[MakeClosure(root_mc), PutVarRef(root_cb_cv)]` right before the trailing `[Undefined, Return]` of `functions[0]`
        Self::insert_into_module_root_body(
            &mut tree.functions[0],
            vec![
                crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::MakeClosure(root_mc),
                    pc_site: None,
                },
                crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutVarRef(root_cb_cv)),
                    pc_site: None,
                },
            ],
        )?;

        Ok(Some(sub_cb_cv))
    }
}
