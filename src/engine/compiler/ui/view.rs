//! Single-frontend Incremental View, Hoisted Event Handler, Control-Flow Region, Component
//! Specialization (`nav.tsx` / `kit.tsx`), and Subscription Bytecode Lowering
//! (`docs/perceus-ui/implementation.md#26-views-and-regions`, `#27-handlers-and-lenses`, `#3-dirty-paths`).
//!
//! Lowers `FrontEndJsxNode`s and `FunctionIr::ops` directly into `TreeBorrow`-verified
//! `StackFnBuilder` `UnlinkedFunction`s with **zero** TypeScript source-text generation (`D9`)
//! and **zero** duplicate runtime kernel strings (`D15`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
use crate::engine::compiler::ui::jsx::{FrontEndJsxAttrValue, FrontEndJsxChild};
use crate::engine::compiler::ui::model::{FlatArgShape, FlatScalarKind, ModelLayout, ModelType};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ResolvedSymbol, closure_name_string, ir_const_string,
};
use crate::engine::compiler::ui::plan::{
    PlannedChildUnit, PlannedCleanup, PlannedParent, PlannedRegion, PlannedRoot, ViewPlan,
    ViewUnitPlan, verify_view_plan,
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
use crate::engine::compiler::ui::view_planner::{
    AnchorTarget, BoundValue, DirectTextChunk, LocalFieldSlot, ModelAccessStep, MountRoot,
    ParentTarget, PlannedHandlerArm, PlannedOp, PlannedUnitBody, SlotPayload, StylePropPatchMode,
    ViewAnalysis, ViewEnv, plan_views,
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
    anim_prop: u16,
    style_prop: u16,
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
            anim_prop: g("__pui_animProp")?,
            style_prop: g("__pui_styleProp")?,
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
// Pure Post-Verification `UnitEmitter` & `ViewEmitter` (`Implementation §2.12`)
// ============================================================================

/// Pre-allocated bundle locals for one planned view unit (`mount`, `patch`, `unmount`).
#[derive(Clone, Debug)]
struct UnitFnLocals {
    mount: (String, u16),
    patch: (String, u16),
    unmount: (String, u16),
}

/// Cursor over pre-allocated handler capture slots from `PlannedHandlerArm`.
/// Asserts 1:1 agreement between `ViewPlanner` and `ViewEmitter` on every handler arm.
#[derive(Clone, Debug, Default)]
struct HandlerSlotCursor {
    cap_nums: VecDeque<usize>,
    cap_strs: VecDeque<usize>,
    vals: VecDeque<usize>,
}

impl HandlerSlotCursor {
    fn from_arm(arm: &PlannedHandlerArm) -> Self {
        Self {
            cap_nums: arm.cap_num_slots.iter().copied().collect(),
            cap_strs: arm.cap_str_slots.iter().copied().collect(),
            vals: arm.val_slots.iter().copied().collect(),
        }
    }
    fn next_cap_num(&mut self) -> Result<usize, String> {
        self.cap_nums
            .pop_front()
            .ok_or_else(|| "ViewEmitter: handler cap_num slot queue underflow".to_owned())
    }
    fn next_cap_str(&mut self) -> Result<usize, String> {
        self.cap_strs
            .pop_front()
            .ok_or_else(|| "ViewEmitter: handler cap_str slot queue underflow".to_owned())
    }
    fn next_val(&mut self) -> Result<usize, String> {
        self.vals
            .pop_front()
            .ok_or_else(|| "ViewEmitter: handler val slot queue underflow".to_owned())
    }
    fn assert_drained(&self, group_id: i32, ev_mask: i32) -> Result<(), String> {
        if !self.cap_nums.is_empty() || !self.cap_strs.is_empty() || !self.vals.is_empty() {
            return Err(format!(
                "ViewEmitter: handler group {group_id} (ev_mask={ev_mask}) left unconsumed planned slots (cap_nums={}, cap_strs={}, vals={})",
                self.cap_nums.len(),
                self.cap_strs.len(),
                self.vals.len(),
            ));
        }
        Ok(())
    }
}

/// Active view unit emitter (`mount` & `patch` builders only; **zero** slot allocation methods,
/// **zero** placeholders, and `unmount` synthesized purely from `ViewUnitPlan`).
struct UnitEmitter {
    unit_id: usize,
    comp_type_id: i32,
    mount_name: String,
    patch_name: String,
    unmount_name: String,
    mount: StackFnBuilder,
    patch: StackFnBuilder,
    ctx_arg_count: u16,
    // `mount` locals
    m_inst: u16,
    m_nb: u16,
    m_qb: u16,
    m_vb: u16,
    m_cnb: u16,
    m_csb: u16,
    m_lnb: u16,
    m_lsb: u16,
    mount_loads_lbl: LabelId,
    mount_body_lbl: LabelId,
    // `patch` locals
    p_inst_arg: u16,
    p_nb: u16,
    p_qb: u16,
    p_vb: u16,
    p_cnb: u16,
    p_csb: u16,
    p_lnb: u16,
    p_lsb: u16,
    p_loc_dirty: u16,
    patch_guard_lbl: LabelId,
    patch_body_lbl: LabelId,
    has_local_state: bool,
    /// Pre-allocated `__pui_VALS` slot per preamble `(scope_id, ir_loc)` from `PlannedUnitBody`.
    preamble_val_offs: BTreeMap<(usize, u16), usize>,
    /// Lazily allocated `(mount_loc, patch_loc)` on this unit's builders per preamble `(scope_id, ir_loc)`.
    preamble_unit_locs: BTreeMap<(usize, u16), (u16, u16)>,
    /// `(mount_idx_loc, patch_idx_loc)` per `find_id` owned by this unit.
    find_unit_locs: BTreeMap<usize, (u16, u16)>,
    /// `sc_tmp` on `unit.mount` per `<FocusScope>` `scope_slot` owned by this unit.
    focus_scope_locs: BTreeMap<usize, u16>,
}

impl UnitEmitter {
    fn mount_parent_arg(&self) -> u16 {
        1 + self.ctx_arg_count
    }
    fn mount_anchor_arg(&self) -> u16 {
        2 + self.ctx_arg_count
    }
    fn ensure_preamble_unit_locs(
        &mut self,
        scope_id: usize,
        ir_loc: u16,
    ) -> Result<(u16, u16), String> {
        let key = (scope_id, ir_loc);
        if let Some(&pair) = self.preamble_unit_locs.get(&key) {
            return Ok(pair);
        }
        let ml = self
            .mount
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let pl = self
            .patch
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        self.preamble_unit_locs.insert(key, (ml, pl));
        Ok((ml, pl))
    }
}

// ============================================================================
// Main View Emitter Orchestrator
// ============================================================================

pub(crate) struct ViewEmitter<'a> {
    prog: &'a mut LinkedProgram,
    layout: &'a ModelLayout,
    summaries: &'a ProgramSummaries,
    dirty: &'a DirtyAllocation,
    dirty_slots: &'a mut DirtyRuntimeSlots,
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
    direct_host: Option<DirectHostLocals>,
    dirty_bits_enabled: bool,
    next_aux_id: usize,
    event_groups: Vec<HoistedEventGroup>,
    fn_inits: Vec<(u16, u32)>,
    extra_closures: BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    obligations: Vec<OwnershipObligation>,
    /// Pre-allocated `(mount, patch, unmount)` bundle locals per `unit_id`.
    unit_fns: BTreeMap<usize, UnitFnLocals>,
    /// `unit_id -> (unmount_fn_name, bundle_local)` for Plan-driven unmount synthesis.
    unit_unmount_fns: BTreeMap<usize, (String, u16)>,
    /// Pre-allocated bundle relay local per `(owner_unit_id, scope_id, ir_loc)` preamble local.
    preamble_relay_locs: BTreeMap<(usize, usize, u16), u16>,
    /// Pre-inferred scalar kind per `(owner_unit_id, scope_id, ir_loc)` preamble local.
    preamble_scalar_kinds: BTreeMap<(usize, usize, u16), FlatScalarKind>,
    /// Pre-allocated bundle relay local per `(owner_unit_id, find_id)` linear-find index.
    find_relay_locs: BTreeMap<(usize, usize), u16>,
    /// Pre-allocated bundle relay local per `owner_unit_id` holding active `inst` of a `local({...})` owner unit.
    local_owner_inst_locs: BTreeMap<usize, u16>,
    /// `(unit_id, region_num_slot) -> arr_regs_bundle_local` for `<For>` dirty-row unregister on unmount.
    list_region_arr_regs: BTreeMap<(usize, usize), u16>,
}

/// Compile all reachable views, hoisted handlers, and subscriptions via the 3-stage pipeline:
/// 1. Pure, builder-free `ViewPlanner` (`view_planner::plan_views`)
/// 2. Pre-emission `verify_view_plan` gate (runs BEFORE any `StackFnBuilder` is created!)
/// 3. Pure `ViewEmitter` consuming the verified `ViewPlan` + `PlannedUnitBody`s.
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
    // Pre-pass: inline `perceus-ui/nav` read helpers (`top`, `canPop`, `depth`) in all reachable components & helpers
    let mod_len = prog.modules.len();
    for mid in 0..mod_len {
        let fn_len = prog.modules[mid].tree.functions.len();
        for fid in 1..fn_len {
            let _ = inline_nav_read_helpers_in_fn(prog, mid, fid);
        }
    }

    // Stage 1: Pure, builder-free `ViewPlanner` pass (`Implementation §2.12`, Step 5)
    let planned = plan_views(
        prog,
        layout,
        summaries,
        dirty,
        styles,
        tx_out,
        host_encoding,
    )?;

    // Stage 2: Pre-Emission `ViewPlanVerifier` Gate — runs BEFORE ANY `StackFnBuilder` or
    // `ModuleIrLinker` local is created!
    if let Err(violations) = verify_view_plan(&planned.view_plan, dirty) {
        return Err(format!(
            "ViewPlan verification failed ({} violation(s)): {}",
            violations.len(),
            violations.join("; ")
        ));
    }

    // Stage 3: Pure `ViewEmitter` pass consuming the verified `ViewPlan` + `PlannedUnitBody`s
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

    // Pre-allocate `(mount_loc, patch_loc, unmount_loc)` on `linker.bundle` for EVERY planned unit
    let mut unit_fns: BTreeMap<usize, UnitFnLocals> = BTreeMap::new();
    let mut unit_unmount_fns: BTreeMap<usize, (String, u16)> = BTreeMap::new();
    for body in &planned.unit_bodies {
        let mount_loc = linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let patch_loc = linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let unmount_loc = linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        unit_unmount_fns.insert(body.unit_id, (body.unmount_name.clone(), unmount_loc));
        unit_fns.insert(
            body.unit_id,
            UnitFnLocals {
                mount: (body.mount_name.clone(), mount_loc),
                patch: (body.patch_name.clone(), patch_loc),
                unmount: (body.unmount_name.clone(), unmount_loc),
            },
        );
    }

    // Pre-allocate bundle relay locals for every cross-unit preamble local & linear-find index
    let mut preamble_relay_locs: BTreeMap<(usize, usize, u16), u16> = BTreeMap::new();
    for &(uid, sid, ir_loc) in &planned.preamble_local_keys {
        let rname = format!("__pui_ploc_u{uid}_s{sid}_{ir_loc}");
        let rloc = linker
            .bundle
            .alloc_local(Some(&rname), false, false, TsTypeHint::Unknown)?;
        preamble_relay_locs.insert((uid, sid, ir_loc), rloc);
    }
    let mut find_relay_locs: BTreeMap<(usize, usize), u16> = BTreeMap::new();
    for &(uid, fid) in &planned.linear_find_keys {
        let rname = format!("__pui_find_idx_u{uid}_{fid}");
        let rloc = linker
            .bundle
            .alloc_local(Some(&rname), false, false, TsTypeHint::Number)?;
        linker.bundle.push_i32(-1);
        linker.bundle.emit(Instruction::PutLocal(rloc));
        find_relay_locs.insert((uid, fid), rloc);
    }

    let mut local_owner_inst_locs: BTreeMap<usize, u16> = BTreeMap::new();
    for body in &planned.unit_bodies {
        if body.has_local_state {
            let rname = format!("__pui_linst_u{}", body.unit_id);
            let rloc = linker
                .bundle
                .alloc_local(Some(&rname), false, false, TsTypeHint::Number)?;
            linker.bundle.push_i32(0);
            linker.bundle.emit(Instruction::PutLocal(rloc));
            local_owner_inst_locs.insert(body.unit_id, rloc);
        }
    }

    let mut vc = ViewEmitter {
        prog,
        layout,
        summaries,
        dirty,
        dirty_slots,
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
        direct_host,
        dirty_bits_enabled,
        next_aux_id: planned.next_unit_id,
        event_groups: Vec::new(),
        fn_inits: Vec::new(),
        extra_closures: BTreeMap::new(),
        obligations: Vec::new(),
        unit_fns,
        unit_unmount_fns,
        preamble_relay_locs,
        preamble_scalar_kinds: planned.preamble_scalar_kinds,
        find_relay_locs,
        local_owner_inst_locs,
        list_region_arr_regs: BTreeMap::new(),
    };

    // Emit every verified view unit (`mount`, `patch`, `unmount`) directly from `ViewPlan` + `PlannedUnitBody`!
    for (unit_plan, unit_body) in planned
        .view_plan
        .units
        .iter()
        .zip(planned.unit_bodies.iter())
    {
        debug_assert_eq!(unit_plan.unit_id, unit_body.unit_id);
        let mut unit = vc.open_unit_from_plan(unit_plan, unit_body)?;
        for op in &unit_body.ops {
            vc.emit_planned_op(&mut unit, op)?;
        }
        vc.finalize_unit_from_plan(unit, unit_plan, unit_body.mod_id, unit_body.span)?;
    }

    // Wrap root `view` entry points if present
    let mut root_mount_local = None;
    let mut root_direct_patch = None;
    let mut root_unmount_local = None;
    if let Some(rmeta) = planned.root_meta {
        let rfns = vc.unit_fns[&rmeta.root_unit_id].clone();
        let (m_name, m_loc) = rfns.mount;
        let (p_name, p_loc) = rfns.patch;
        let (_u_name, u_loc) = rfns.unmount;

        let entry_mount_loc = vc.linker.bundle.alloc_local(
            Some("__pui_view_mount"),
            false,
            false,
            TsTypeHint::Unknown,
        )?;
        let mut emb = StackFnBuilder::new(Some("__pui_view_mount"));
        emb.add_param("m", vc.root_hint)?;
        if let Some(dh) = vc.direct_host {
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
        emb.push_i32(1);
        emb.push_i32(0);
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
                rmeta.module_id,
                rmeta.span,
                false,
            ));
        }

        root_mount_local = Some(entry_mount_loc);
        root_direct_patch = Some((p_name, p_loc));
        root_unmount_local = Some(u_loc);
    }

    // Compile `subscriptions(m, sub)` (`TreeBorrow`) if declared on `defineApp`
    let subs_fn_local = vc.compile_subscriptions_fn()?;

    // Emit central hoisted event dispatcher `__pui_aot_dispatch_event(hid, inst, evMask, a0, a1)`
    let has_events = !vc.event_groups.is_empty();
    let event_dispatcher_local = vc.build_central_event_dispatcher()?;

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
        view_plan: planned.view_plan,
    })
}

impl<'a> ViewEmitter<'a> {
    fn analysis(&self) -> ViewAnalysis<'_> {
        ViewAnalysis {
            prog: self.prog,
            layout: self.layout,
        }
    }

    #[allow(clippy::type_complexity)]
    fn unit_fn_triple(&self, uid: usize) -> ((String, u16), (String, u16), (String, u16)) {
        let f = &self.unit_fns[&uid];
        (f.mount.clone(), f.patch.clone(), f.unmount.clone())
    }

    #[allow(clippy::type_complexity)]
    fn branch_fn_triples(
        &self,
        unit_ids: &[Option<usize>],
    ) -> Vec<((String, u16), (String, u16), (String, u16))> {
        let dummy = (
            (String::new(), 0u16),
            (String::new(), 0u16),
            (String::new(), 0u16),
        );
        unit_ids
            .iter()
            .map(|opt| opt.map_or_else(|| dummy.clone(), |uid| self.unit_fn_triple(uid)))
            .collect()
    }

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

    /// Open a unit's `mount` and `patch` builders with exact known `unit_plan.slot_counts`
    /// (**zero** `UnitSlotPlaceholders`, **zero** `emit_i32_placeholder` / `patch_i32_placeholder`).
    fn open_unit_from_plan(
        &mut self,
        unit_plan: &ViewUnitPlan,
        body: &PlannedUnitBody,
    ) -> Result<UnitEmitter, String> {
        let sc = &unit_plan.slot_counts;
        let mut mb = StackFnBuilder::new(Some(&body.mount_name));
        mb.add_param("m", self.root_hint)?;
        for (an, ah) in &body.ctx_arg_hints {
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
        mb.push_i32(body.comp_type_id);
        mb.push_i32(0);
        mb.push_i32(sc.nodes as i32);
        mb.push_i32(sc.nums as i32);
        mb.push_i32(sc.cap_nums as i32);
        mb.push_i32(sc.cap_strs as i32);
        mb.push_i32(sc.loc_nums as i32);
        mb.push_i32(sc.loc_strs as i32);
        mb.push_i32(sc.vals as i32);
        mb.emit(Instruction::Call(9));
        mb.emit(Instruction::PutLocal(m_inst));

        let mount_loads_lbl = mb.new_label();
        let mount_body_lbl = mb.new_label();
        mb.emit_jump(JumpOp::Goto, mount_loads_lbl);
        mb.bind_label(mount_body_lbl)?;

        // ---- `patch(m, [ctx..], inst)` ----
        let mut pb = StackFnBuilder::new(Some(&body.patch_name));
        pb.add_param("m", self.root_hint)?;
        for (an, ah) in &body.ctx_arg_hints {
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

        Ok(UnitEmitter {
            unit_id: body.unit_id,
            comp_type_id: body.comp_type_id,
            mount_name: body.mount_name.clone(),
            patch_name: body.patch_name.clone(),
            unmount_name: body.unmount_name.clone(),
            mount: mb,
            patch: pb,
            ctx_arg_count: body.ctx_arg_count,
            m_inst,
            m_nb,
            m_qb,
            m_vb,
            m_cnb,
            m_csb,
            m_lnb,
            m_lsb,
            mount_loads_lbl,
            mount_body_lbl,
            p_inst_arg,
            p_nb,
            p_qb,
            p_vb,
            p_cnb,
            p_csb,
            p_lnb,
            p_lsb,
            p_loc_dirty,
            patch_guard_lbl,
            patch_body_lbl,
            has_local_state: body.has_local_state,
            preamble_val_offs: body.preamble_val_offs.clone(),
            preamble_unit_locs: BTreeMap::new(),
            find_unit_locs: BTreeMap::new(),
            focus_scope_locs: BTreeMap::new(),
        })
    }

    fn finalize_unit_from_plan(
        &mut self,
        mut unit: UnitEmitter,
        unit_plan: &ViewUnitPlan,
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(), String> {
        let m_parent = unit.mount_parent_arg();
        let m_anchor = unit.mount_anchor_arg();

        // 1. Emit `mount` fragment-region wrapper and root handle return from `unit_plan`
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
        unit.mount.bind_label(unit.mount_loads_lbl)?;
        if let Some(&r_loc) = self.local_owner_inst_locs.get(&unit.unit_id) {
            let rname = format!("__pui_linst_u{}", unit.unit_id);
            let rcv = unit
                .mount
                .capture_parent_local(r_loc, &rname, false, false)?;
            unit.mount.emit(Instruction::GetLocal(unit.m_inst));
            unit.mount.emit(Instruction::PutVarRef(rcv));
        }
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
        unit.mount.emit_jump(JumpOp::Goto, unit.mount_body_lbl);

        // 2. Emit `patch` subtree dirty-mask guard and base loads from `unit_plan`
        unit.patch.emit(Instruction::Undefined);
        unit.patch.emit(Instruction::Return);

        let patch_loads_lbl = unit.patch.new_label();
        unit.patch.bind_label(unit.patch_guard_lbl)?;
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
            unit.patch.emit(Instruction::GetArg(unit.p_inst_arg));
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
        if let Some(&r_loc) = self.local_owner_inst_locs.get(&unit.unit_id) {
            let rname = format!("__pui_linst_u{}", unit.unit_id);
            let rcv = unit
                .patch
                .capture_parent_local(r_loc, &rname, false, false)?;
            unit.patch.emit(Instruction::GetArg(unit.p_inst_arg));
            unit.patch.emit(Instruction::PutVarRef(rcv));
        }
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
                unit.patch.emit(Instruction::GetArg(unit.p_inst_arg));
                unit.patch.emit(Instruction::GetArrayEl);
                unit.patch.emit(Instruction::PutLocal(dst_loc));
            }
        }
        unit.patch.emit_jump(JumpOp::Goto, unit.patch_body_lbl);

        // 3. Synthesize `unmount(inst, destroyRoot)` purely from `unit_plan.derive_expected_cleanups()`!
        let unmount_uf = self.emit_unit_unmount_from_plan(&unit.unmount_name, unit_plan)?;

        let mount_uf = unit.mount.finish("__pui_view.ts", self.schemas.clone())?;
        let patch_uf = unit.patch.finish("__pui_view.ts", self.schemas.clone())?;

        let fns = self.unit_fns[&unit_plan.unit_id].clone();
        let mc = self.linker.bundle.add_child(mount_uf)?;
        let pc = self.linker.bundle.add_child(patch_uf)?;
        let uc = self.linker.bundle.add_child(unmount_uf)?;
        self.fn_inits.push((fns.mount.1, mc));
        self.fn_inits.push((fns.patch.1, pc));
        self.fn_inits.push((fns.unmount.1, uc));

        if self.root_ty.is_linear_heap() {
            self.obligations
                .push((unit.mount_name.clone(), mod_id, span, false));
            self.obligations
                .push((unit.patch_name.clone(), mod_id, span, false));
        }
        Ok(())
    }

    fn emit_planned_op(&mut self, unit: &mut UnitEmitter, op: &PlannedOp) -> Result<(), String> {
        match op {
            PlannedOp::PreambleLocalFieldInit {
                field_slot,
                mod_id,
                fn_id,
                val_range,
                env,
            } => {
                let mut e = env.clone();
                self.emit_expr_slice(unit, false, *mod_id, *fn_id, val_range.clone(), &mut e)?;
                match *field_slot {
                    LocalFieldSlot::Num {
                        off,
                        is_bool: false,
                    } => {
                        let v_t = unit
                            .mount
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
                    }
                    LocalFieldSlot::Num { off, is_bool: true } => {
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
                    }
                    LocalFieldSlot::Str { off } => {
                        let v_t =
                            unit.mount
                                .alloc_local(None, false, false, TsTypeHint::Primitive)?;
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
                    }
                    LocalFieldSlot::Val { off } => {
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
                    }
                }
            }
            PlannedOp::PreambleLinearFind {
                find_id,
                mod_id,
                fn_id,
                call_range,
                env,
            } => {
                let mount_idx_loc =
                    unit.mount
                        .alloc_local(None, false, false, TsTypeHint::Number)?;
                let patch_idx_loc =
                    unit.patch
                        .alloc_local(None, false, false, TsTypeHint::Number)?;
                unit.find_unit_locs
                    .insert(*find_id, (mount_idx_loc, patch_idx_loc));
                let relay_loc = self.find_relay_locs[&(unit.unit_id, *find_id)];
                let relay_name = format!("__pui_find_idx_u{}_{}", unit.unit_id, find_id);
                for is_patch in [false, true] {
                    let mut e = env.clone();
                    let emitted = self.try_emit_inline_borrow_array_op_inner(
                        unit,
                        is_patch,
                        *mod_id,
                        *fn_id,
                        call_range.start,
                        call_range.end,
                        &mut e,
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
                    let rcv = b.capture_parent_local(relay_loc, &relay_name, false, false)?;
                    b.emit(Instruction::PutVarRef(rcv));
                }
            }
            PlannedOp::PreambleExpr {
                mod_id,
                fn_id,
                range,
                env,
            } => {
                for is_patch in [false, true] {
                    let mut e = env.clone();
                    self.emit_expr_slice(unit, is_patch, *mod_id, *fn_id, range.clone(), &mut e)?;
                }
            }
            PlannedOp::MultiReturnRegion {
                region_slot,
                mod_id,
                fn_id,
                preamble_end,
                return_jsx_sites,
                branch_unit_ids,
                parent,
                anchor,
                env,
            } => {
                let branch_units = self.branch_fn_triples(branch_unit_ids);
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
                    self.emit_push_parent(&mut unit.mount, m_nb, *parent)?;
                    self.emit_push_anchor(&mut unit.mount, *anchor);
                    unit.mount.push_i32(4);
                    unit.mount.emit(Instruction::Call(3));
                    unit.mount.emit(Instruction::PutLocal(reg_tmp));
                    Self::emit_write_nums_slot(
                        &mut unit.mount,
                        self.k.nums,
                        m_qb,
                        *region_slot,
                        |b2| {
                            b2.emit(Instruction::GetLocal(reg_tmp));
                            Ok(())
                        },
                    )?;
                }
                for is_patch in [false, true] {
                    let choice_loc = if is_patch {
                        unit.patch
                            .alloc_local(None, false, false, TsTypeHint::Number)?
                    } else {
                        unit.mount
                            .alloc_local(None, false, false, TsTypeHint::Number)?
                    };
                    let mut e = env.clone();
                    self.emit_multi_return_selector(
                        unit,
                        is_patch,
                        *mod_id,
                        *fn_id,
                        *preamble_end,
                        return_jsx_sites,
                        &mut e,
                        choice_loc,
                    )?;
                    self.emit_branch_region_update(
                        unit,
                        is_patch,
                        *region_slot,
                        choice_loc,
                        false,
                        &branch_units,
                        &e,
                    )?;
                }
            }
            PlannedOp::HostCreate {
                node_slot,
                inner_node_slot,
                kind,
                host_type,
                static_style_id,
                parent,
                anchor,
            } => {
                let cr_cv =
                    unit.mount
                        .capture_parent_local(self.k.create, "__pui_create", false, false)?;
                let nid_tmp = unit
                    .mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?;
                unit.mount.emit(Instruction::GetVarRef(cr_cv));
                unit.mount.push_i32(*host_type);
                let m_nb = unit.m_nb;
                self.emit_push_parent(&mut unit.mount, m_nb, *parent)?;
                self.emit_push_anchor(&mut unit.mount, *anchor);
                unit.mount
                    .push_i32(static_style_id.unwrap_or(STYLE_ID_NONE));
                unit.mount.emit(Instruction::Call(4));
                unit.mount.emit(Instruction::PutLocal(nid_tmp));
                Self::emit_write_nodes_slot(
                    &mut unit.mount,
                    self.k.nodes,
                    unit.m_nb,
                    *node_slot,
                    |b2| {
                        b2.emit(Instruction::GetLocal(nid_tmp));
                        Ok(())
                    },
                )?;
                if let Some(in_slot) = *inner_node_slot {
                    if *kind == IntrinsicKind::ElemScroll {
                        let pr_cv = unit.mount.capture_parent_local(
                            self.k.prop,
                            "__pui_prop",
                            false,
                            false,
                        )?;
                        unit.mount.emit(Instruction::GetVarRef(pr_cv));
                        unit.mount.emit(Instruction::GetLocal(nid_tmp));
                        unit.mount.push_i32(30);
                        unit.mount.push_i32(1);
                        unit.mount.emit(Instruction::Call(3));
                        unit.mount.emit(Instruction::Drop);
                    }
                    let inner_type = if *kind == IntrinsicKind::ElemTextInput {
                        1
                    } else {
                        0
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
            PlannedOp::DynamicClass {
                node_slot,
                style_num_slot,
                mod_id,
                compiled_class,
                env,
            } => {
                let mut e = env.clone();
                self.emit_dynamic_class_update(
                    unit,
                    *mod_id,
                    *node_slot,
                    *style_num_slot,
                    compiled_class,
                    &mut e,
                )?;
            }
            PlannedOp::StyleObject {
                node_slot,
                eff_mod,
                eff_fn,
                fields,
                env,
            } => {
                let mut e = env.clone();
                self.emit_style_object_fields(unit, *eff_mod, *eff_fn, *node_slot, fields, &mut e)?;
            }
            PlannedOp::DebugName {
                node_slot,
                mod_id,
                owner_fn,
                value,
                env,
            } => {
                let mut e = env.clone();
                self.emit_debug_name_attr(unit, *mod_id, *owner_fn, *node_slot, value, &mut e)?;
            }
            PlannedOp::HitRect {
                node_slot,
                mod_id,
                owner_fn,
                value,
                env,
            } => {
                let mut e = env.clone();
                self.emit_hit_rect_attr(unit, *mod_id, *owner_fn, *node_slot, value, &mut e)?;
            }
            PlannedOp::Focusable {
                node_slot,
                mod_id,
                owner_fn,
                attr,
                force,
                env,
            } => {
                let mut e = env.clone();
                self.emit_focusable_attr(
                    unit,
                    *mod_id,
                    *owner_fn,
                    *node_slot,
                    attr.as_ref(),
                    *force,
                    &mut e,
                )?;
            }
            PlannedOp::ImageSrc {
                node_slot,
                tex_slot,
                mod_id,
                owner_fn,
                value,
                env,
            } => {
                let mut e = env.clone();
                self.emit_image_src_attr(
                    unit, *mod_id, *owner_fn, *node_slot, *tex_slot, value, &mut e,
                )?;
            }
            PlannedOp::NumericProp {
                node_slot,
                prop_id,
                num_slot,
                mod_id,
                owner_fn,
                value,
                env,
            } => {
                let mut e = env.clone();
                self.emit_numeric_prop_binding(
                    unit, *mod_id, *owner_fn, *node_slot, *prop_id, *num_slot, value, &mut e,
                )?;
            }
            PlannedOp::HoistedEvents {
                node_slot,
                group_id,
                combined_mask,
                arms,
            } => {
                let mut compiled_arms: Vec<(i32, (String, u16))> = Vec::with_capacity(arms.len());
                for arm in arms {
                    let mut cursor = HandlerSlotCursor::from_arm(arm);
                    let fn_ref = self.compile_hoisted_handler_fn(
                        unit,
                        &mut cursor,
                        *group_id,
                        arm.mod_id,
                        arm.arrow_fn_id,
                        arm.ev_mask,
                        &arm.outer_env,
                    )?;
                    cursor.assert_drained(*group_id, arm.ev_mask)?;
                    compiled_arms.push((arm.ev_mask, fn_ref));
                }
                self.event_groups.push(HoistedEventGroup {
                    group_id: *group_id,
                    arms: compiled_arms,
                });
                let be_cv = unit.mount.capture_parent_local(
                    self.k.bind_event,
                    "__pui_bindEvent",
                    false,
                    false,
                )?;
                unit.mount.emit(Instruction::GetVarRef(be_cv));
                Self::emit_read_nodes_slot(&mut unit.mount, self.k.nodes, unit.m_nb, *node_slot)?;
                unit.mount.push_i32(*combined_mask);
                unit.mount.push_i32(*group_id);
                unit.mount.emit(Instruction::GetLocal(unit.m_inst));
                unit.mount.emit(Instruction::Call(4));
                unit.mount.emit(Instruction::Drop);
            }
            PlannedOp::TextStatic { node_slot, text } => {
                if let Some(dh) = self.direct_host {
                    Self::emit_bump_cost(&mut unit.mount, self.k.cost, 2, 1)?;
                    let nid_loc = unit
                        .mount
                        .alloc_local(None, false, false, TsTypeHint::Number)?;
                    Self::emit_read_nodes_slot(
                        &mut unit.mount,
                        self.k.nodes,
                        unit.m_nb,
                        *node_slot,
                    )?;
                    unit.mount.emit(Instruction::PutLocal(nid_loc));
                    let tx_cv =
                        unit.mount
                            .capture_parent_local(dh.text, "__pui_h_text", false, false)?;
                    unit.mount.emit(Instruction::GetVarRef(tx_cv));
                    unit.mount.emit(Instruction::GetLocal(nid_loc));
                    unit.mount.push_str(text)?;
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
                        *node_slot,
                    )?;
                    unit.mount.push_str(text)?;
                    unit.mount.emit(Instruction::Call(2));
                    unit.mount.emit(Instruction::Drop);
                }
            }
            PlannedOp::TextDirectE3 {
                node_slot,
                mod_id,
                owner_fn,
                chunks,
                dyn_val_slots,
                env,
            } => {
                let dh_text = self
                    .direct_host
                    .expect("TextDirectE3 requires HostEncoding::Direct")
                    .text;
                let mut e = env.clone();
                self.emit_direct_e3_text_chunks(
                    unit,
                    *mod_id,
                    *owner_fn,
                    *node_slot,
                    dh_text,
                    chunks,
                    dyn_val_slots,
                    &mut e,
                )?;
            }
            PlannedOp::TextDynamic {
                node_slot,
                txt_val_slot,
                mod_id,
                owner_fn,
                children,
                env,
            } => {
                let mut e = env.clone();
                self.emit_dynamic_text_children(
                    unit,
                    *mod_id,
                    *owner_fn,
                    *node_slot,
                    *txt_val_slot,
                    children,
                    &mut e,
                )?;
            }
            PlannedOp::TextInputWiring {
                node_slot,
                inner_text_slot,
                disp_val_slot,
                raw_val_slot,
                mod_id,
                owner_fn,
                value_attr,
                placeholder_attr,
                is_password,
                is_disabled,
                env,
            } => {
                let mut e = env.clone();
                self.emit_text_input_wiring(
                    unit,
                    *mod_id,
                    *owner_fn,
                    *node_slot,
                    *inner_text_slot,
                    *disp_val_slot,
                    *raw_val_slot,
                    value_attr.as_ref(),
                    placeholder_attr.as_ref(),
                    *is_password,
                    *is_disabled,
                    &mut e,
                )?;
            }
            PlannedOp::ScrollWiring {
                node_slot,
                inner_content_slot,
                mod_id,
                owner_fn,
                horizontal,
                content_h,
                viewport_h,
                init_off,
                env,
            } => {
                let mut e = env.clone();
                self.emit_scroll_wiring(
                    unit,
                    *mod_id,
                    *owner_fn,
                    *node_slot,
                    *inner_content_slot,
                    *horizontal,
                    content_h.as_ref(),
                    viewport_h.as_ref(),
                    init_off.as_ref(),
                    &mut e,
                )?;
            }
            PlannedOp::InlineCondRegion {
                region_slot,
                mod_id,
                owner_fn,
                cond_range,
                else_unit_id,
                then_unit_id,
                keep_alive,
                parent,
                anchor,
                env,
            } => {
                let has_else = else_unit_id.is_some();
                let has_then = then_unit_id.is_some();
                let branch_units = self.branch_fn_triples(&[*else_unit_id, *then_unit_id]);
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
                    self.emit_push_parent(&mut unit.mount, m_nb, *parent)?;
                    self.emit_push_anchor(&mut unit.mount, *anchor);
                    unit.mount.push_i32(2);
                    unit.mount.emit(Instruction::Call(3));
                    unit.mount.emit(Instruction::PutLocal(reg_tmp));
                    Self::emit_write_nums_slot(
                        &mut unit.mount,
                        self.k.nums,
                        m_qb,
                        *region_slot,
                        |b2| {
                            b2.emit(Instruction::GetLocal(reg_tmp));
                            Ok(())
                        },
                    )?;
                }
                for is_patch in [false, true] {
                    let choice_loc = if is_patch {
                        unit.patch
                            .alloc_local(None, false, false, TsTypeHint::Number)?
                    } else {
                        unit.mount
                            .alloc_local(None, false, false, TsTypeHint::Number)?
                    };
                    let mut e = env.clone();
                    self.emit_expr_slice(
                        unit,
                        is_patch,
                        *mod_id,
                        *owner_fn,
                        cond_range.clone(),
                        &mut e,
                    )?;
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
                        *region_slot,
                        choice_loc,
                        *keep_alive,
                        &branch_units,
                        &e,
                    )?;
                }
            }
            PlannedOp::InlineMultiBranchRegion {
                region_slot,
                mod_id,
                owner_fn,
                arm_conds,
                fb_idx,
                branch_unit_ids,
                keep_alive,
                parent,
                anchor,
                env,
            } => {
                let branch_units = self.branch_fn_triples(branch_unit_ids);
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
                    self.emit_push_parent(&mut unit.mount, m_nb, *parent)?;
                    self.emit_push_anchor(&mut unit.mount, *anchor);
                    unit.mount.push_i32((branch_units.len().max(2)) as i32);
                    unit.mount.emit(Instruction::Call(3));
                    unit.mount.emit(Instruction::PutLocal(reg_tmp));
                    Self::emit_write_nums_slot(
                        &mut unit.mount,
                        self.k.nums,
                        m_qb,
                        *region_slot,
                        |b2| {
                            b2.emit(Instruction::GetLocal(reg_tmp));
                            Ok(())
                        },
                    )?;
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
                    let mut e = env.clone();
                    for (cond_range, branch_id) in arm_conds {
                        self.emit_expr_slice(
                            unit,
                            is_patch,
                            *mod_id,
                            *owner_fn,
                            cond_range.clone(),
                            &mut e,
                        )?;
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let next_arm = b.new_label();
                        b.emit_jump(JumpOp::IfFalse, next_arm);
                        b.push_i32(*branch_id);
                        b.emit(Instruction::PutLocal(choice_loc));
                        b.emit_jump(JumpOp::Goto, done_lbl);
                        b.bind_label(next_arm)?;
                    }
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.push_i32(*fb_idx);
                    b.emit(Instruction::PutLocal(choice_loc));
                    b.bind_label(done_lbl)?;

                    self.emit_branch_region_update(
                        unit,
                        is_patch,
                        *region_slot,
                        choice_loc,
                        *keep_alive,
                        &branch_units,
                        &e,
                    )?;
                }
            }
            PlannedOp::DeferRegion {
                loc_slot,
                region_slot,
                mod_id,
                owner_fn,
                frames_attr,
                else_unit_id,
                then_unit_id,
                parent,
                anchor,
                env,
            } => {
                let has_else = else_unit_id.is_some();
                let has_then = then_unit_id.is_some();
                let branch_units = self.branch_fn_triples(&[*else_unit_id, *then_unit_id]);
                let mut e = env.clone();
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
                    self.emit_push_parent(&mut unit.mount, m_nb, *parent)?;
                    self.emit_push_anchor(&mut unit.mount, *anchor);
                    unit.mount.push_i32(2);
                    unit.mount.emit(Instruction::Call(3));
                    unit.mount.emit(Instruction::PutLocal(reg_tmp));
                    Self::emit_write_nums_slot(
                        &mut unit.mount,
                        self.k.nums,
                        m_qb,
                        *region_slot,
                        |b2| {
                            b2.emit(Instruction::GetLocal(reg_tmp));
                            Ok(())
                        },
                    )?;

                    let frames_tmp =
                        unit.mount
                            .alloc_local(None, false, false, TsTypeHint::Number)?;
                    if let Some(fv) = frames_attr {
                        self.emit_attr_value_expr(unit, false, *mod_id, *owner_fn, fv, &mut e)?;
                    } else {
                        unit.mount.push_i32(1);
                    }
                    unit.mount.emit(Instruction::PutLocal(frames_tmp));
                    unit.mount.emit(Instruction::GetVarRef(di_cv));
                    unit.mount.emit(Instruction::GetLocal(m_inst));
                    unit.mount.push_i32(*loc_slot as i32);
                    unit.mount.emit(Instruction::GetLocal(frames_tmp));
                    unit.mount.emit(Instruction::Call(3));
                    unit.mount.emit(Instruction::Drop);

                    let m_choice =
                        unit.mount
                            .alloc_local(None, false, false, TsTypeHint::Number)?;
                    unit.mount.push_i32(if has_else { 0 } else { -1 });
                    unit.mount.emit(Instruction::PutLocal(m_choice));
                    self.emit_branch_region_update(
                        unit,
                        false,
                        *region_slot,
                        m_choice,
                        false,
                        &branch_units,
                        &e,
                    )?;
                }
                {
                    let p_choice =
                        unit.patch
                            .alloc_local(None, false, false, TsTypeHint::Number)?;
                    let ln_cv = unit.patch.capture_parent_local(
                        self.k.loc_nums,
                        "__pui_LOC_NUMS",
                        true,
                        false,
                    )?;
                    unit.patch.emit(Instruction::GetVarRef(ln_cv));
                    unit.patch.emit(Instruction::GetLocal(unit.p_lnb));
                    if *loc_slot > 0 {
                        unit.patch.push_i32(*loc_slot as i32);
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
                        *region_slot,
                        p_choice,
                        false,
                        &branch_units,
                        &e,
                    )?;
                }
            }
            PlannedOp::SwitchRegion {
                region_slot,
                mod_id,
                owner_fn,
                match_conds,
                fb_idx,
                branch_unit_ids,
                keep_alive,
                parent,
                anchor,
                env,
            } => {
                let branch_units = self.branch_fn_triples(branch_unit_ids);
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
                    self.emit_push_parent(&mut unit.mount, m_nb, *parent)?;
                    self.emit_push_anchor(&mut unit.mount, *anchor);
                    unit.mount.push_i32((branch_units.len().max(2)) as i32);
                    unit.mount.emit(Instruction::Call(3));
                    unit.mount.emit(Instruction::PutLocal(reg_tmp));
                    Self::emit_write_nums_slot(
                        &mut unit.mount,
                        self.k.nums,
                        m_qb,
                        *region_slot,
                        |b2| {
                            b2.emit(Instruction::GetLocal(reg_tmp));
                            Ok(())
                        },
                    )?;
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
                    let mut e = env.clone();
                    for (idx, w_range) in match_conds.iter().enumerate() {
                        self.emit_expr_slice(
                            unit,
                            is_patch,
                            *mod_id,
                            *owner_fn,
                            w_range.clone(),
                            &mut e,
                        )?;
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
                    b.push_i32(*fb_idx);
                    b.emit(Instruction::PutLocal(choice_loc));
                    b.bind_label(done_lbl)?;

                    self.emit_branch_region_update(
                        unit,
                        is_patch,
                        *region_slot,
                        choice_loc,
                        *keep_alive,
                        &branch_units,
                        &e,
                    )?;
                }
            }
            PlannedOp::ForRegion {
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
                env,
            } => {
                let mut e = env.clone();
                self.emit_for_region_body(
                    unit,
                    *region_slot,
                    *mod_id,
                    *owner_fn,
                    each_range.clone(),
                    each_bv.as_ref(),
                    linear_arr_chain.as_ref(),
                    *is_linear_heap_arr,
                    *key_arrow,
                    key_field_info.as_ref(),
                    *is_string_key,
                    *where_arrow,
                    *row_uses_pos_idx,
                    *non_model_source_val_slot,
                    *row_unit_id,
                    *takes_src_arr_arg,
                    row_read_paths_d0,
                    *fb_unit_opt,
                    *parent,
                    *anchor,
                    &mut e,
                )?;
            }
            PlannedOp::IndexRegion {
                region_slot,
                mod_id,
                owner_fn,
                each_range,
                is_count_mode,
                idx_row_unit_id,
                parent,
                anchor,
                env,
            } => {
                let mut e = env.clone();
                self.emit_index_region_body(
                    unit,
                    *region_slot,
                    *mod_id,
                    *owner_fn,
                    each_range.clone(),
                    *is_count_mode,
                    *idx_row_unit_id,
                    *parent,
                    *anchor,
                    &mut e,
                )?;
            }
            PlannedOp::FocusScope {
                scope_slot,
                mod_id,
                owner_fn,
                scope_attr,
                trap,
                env,
            } => {
                let mut e = env.clone();
                if let Some(sa) = scope_attr {
                    self.emit_attr_value_expr(unit, false, *mod_id, *owner_fn, sa, &mut e)?;
                } else {
                    unit.mount.push_i32(0);
                }
                let sc_tmp = unit
                    .mount
                    .alloc_local(None, false, false, TsTypeHint::Number)?;
                unit.mount.push_i32(0);
                unit.mount.emit(Instruction::BitOr);
                unit.mount.emit(Instruction::PutLocal(sc_tmp));
                unit.focus_scope_locs.insert(*scope_slot, sc_tmp);
                Self::emit_write_nums_slot(
                    &mut unit.mount,
                    self.k.nums,
                    unit.m_qb,
                    *scope_slot,
                    |b2| {
                        b2.emit(Instruction::GetLocal(sc_tmp));
                        Ok(())
                    },
                )?;
                if *trap {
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
                } else {
                    Self::emit_write_nums_slot(
                        &mut unit.mount,
                        self.k.nums,
                        unit.m_qb,
                        *scope_slot,
                        |b2| {
                            b2.push_i32(0);
                            Ok(())
                        },
                    )?;
                }
            }
            PlannedOp::ChildComponent {
                child_unit_id,
                child_inst_slot,
                child_node_slot,
                parent,
                anchor,
            } => {
                let parent_ctx = unit.ctx_arg_count;
                let cfns = self.unit_fns[child_unit_id].clone();
                let (cm_name, cm_loc) = cfns.mount;
                let (cp_name, cp_loc) = cfns.patch;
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
                    self.emit_push_parent(&mut unit.mount, m_nb, *parent)?;
                    self.emit_push_anchor(&mut unit.mount, *anchor);
                    unit.mount.emit(Instruction::Call(3 + parent_ctx));
                    unit.mount.emit(Instruction::PutLocal(rnode_t));

                    Self::emit_write_nodes_slot(
                        &mut unit.mount,
                        self.k.nodes,
                        m_nb,
                        *child_node_slot,
                        |b2| {
                            b2.emit(Instruction::GetLocal(rnode_t));
                            Ok(())
                        },
                    )?;
                    Self::emit_write_nums_slot(
                        &mut unit.mount,
                        self.k.nums,
                        m_qb,
                        *child_inst_slot,
                        |b2| {
                            b2.emit(Instruction::GetVarRef(lmi_cv));
                            Ok(())
                        },
                    )?;
                }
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
                    Self::emit_read_nums_slot(
                        &mut unit.patch,
                        self.k.nums,
                        p_qb,
                        *child_inst_slot,
                    )?;
                    unit.patch.push_i32(0);
                    unit.patch.emit(Instruction::BitOr);
                    unit.patch.emit(Instruction::Call(2 + parent_ctx));
                    unit.patch.emit(Instruction::Drop);
                }
            }
            PlannedOp::LinkSiblingAnchors {
                roots,
                outer_anchor,
            } => {
                self.emit_link_sibling_anchors(unit, roots, *outer_anchor)?;
            }
        }
        Ok(())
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
        unit: &mut UnitEmitter,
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

    fn emit_multi_return_selector(
        &mut self,
        unit: &mut UnitEmitter,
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

    /// Emit the zero-closure `__pui_branchBegin` state machine calling direct `CallBorrow` branch `mount`/`patch`/`unmount`s!
    #[allow(clippy::type_complexity)]
    fn emit_branch_region_update(
        &self,
        unit: &mut UnitEmitter,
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

    #[allow(clippy::too_many_arguments)]
    fn emit_for_region_body(
        &mut self,
        unit: &mut UnitEmitter,
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        each_range: Range<usize>,
        each_bv: Option<&BoundValue>,
        linear_arr_chain: Option<&Vec<String>>,
        is_linear_heap_arr: bool,
        key_arrow: Option<(ModuleId, FunctionId)>,
        key_field_info: Option<&(String, bool)>,
        is_string_key: bool,
        where_arrow: Option<(ModuleId, FunctionId)>,
        row_uses_pos_idx: bool,
        non_model_source_val_slot: Option<usize>,
        row_unit_id: usize,
        takes_src_arr_arg: bool,
        row_read_paths_d0: &BTreeSet<ModelPath>,
        fb_unit_id_opt: Option<(usize, usize)>,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let parent_ctx = unit.ctx_arg_count;
        let arr_regs_bundle_local = if is_linear_heap_arr && let Some(chain) = linear_arr_chain {
            let (_, rloc) = self
                .dirty_slots
                .ensure_array_path_regions(chain, self.linker)?;
            self.list_region_arr_regs
                .insert((unit.unit_id, region_slot), rloc);
            Some(rloc)
        } else {
            None
        };
        let row_unit_triple = self.unit_fn_triple(row_unit_id);
        let fb_unit_opt =
            fb_unit_id_opt.map(|(fb_slot, fb_uid)| (fb_slot, self.unit_fn_triple(fb_uid), fb_uid));
        let each_bv = each_bv.cloned();
        let elem_ty_opt = match &each_bv {
            Some(BoundValue::ModelPath {
                ty: Some(ModelType::Array(inner)),
                ..
            }) => Some((**inner).clone()),
            _ => None,
        };
        let linear_arr_chain = linear_arr_chain.cloned();
        let key_field_info = key_field_info.cloned();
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
                    self.build_array_elem_local_read_bv_compat(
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
                        let sf_cv = b.capture_parent_local(
                            self.dirty_slots.array_struct_flags_local,
                            "__pui_arr_sf",
                            false,
                            false,
                        )?;
                        b.emit(Instruction::GetVarRef(sf_cv));
                        b.push_i32(3);
                        b.emit(Instruction::StrictEq);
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
        let _ = (&ru_name, ru_loc, &each_bv, non_model_source_val_slot);
        Ok(())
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

    #[allow(clippy::too_many_arguments)]
    fn emit_index_region_body(
        &mut self,
        unit: &mut UnitEmitter,
        region_slot: usize,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        each_range: Range<usize>,
        is_count_mode: bool,
        idx_row_uid: usize,
        parent: ParentTarget,
        anchor: AnchorTarget,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
        let parent_ctx = unit.ctx_arg_count;
        let ((rm_name, rm_loc), (rp_name, rp_loc), (ru_name, ru_loc)) =
            self.unit_fn_triple(idx_row_uid);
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
        let _ = (&ru_name, ru_loc);
        Ok(())
    }

    fn emit_dynamic_class_update(
        &mut self,
        unit: &mut UnitEmitter,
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

    fn emit_style_object_fields(
        &mut self,
        unit: &mut UnitEmitter,
        eff_mod: ModuleId,
        eff_fn: FunctionId,
        node_slot: usize,
        fields: &[(i32, usize, Range<usize>, StylePropPatchMode)],
        eff_env: &mut ViewEnv,
    ) -> Result<(), String> {
        for &(prop_id, num_slot, ref val_range, patch_mode) in fields {
            for is_patch in [false, true] {
                self.emit_expr_slice(unit, is_patch, eff_mod, eff_fn, val_range.clone(), eff_env)?;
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
                match (is_patch, patch_mode) {
                    (
                        true,
                        StylePropPatchMode::Animate {
                            dur_ms,
                            easing,
                            delay_ms,
                        },
                    ) => {
                        let ap_cv = b.capture_parent_local(
                            self.k.anim_prop,
                            "__pui_animProp",
                            false,
                            false,
                        )?;
                        b.emit(Instruction::GetVarRef(ap_cv));
                        Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
                        b.push_i32(prop_id);
                        b.emit(Instruction::GetLocal(v_loc));
                        b.push_i32(i32::from(dur_ms));
                        b.push_i32(i32::from(easing));
                        b.push_i32(i32::from(delay_ms));
                        b.emit(Instruction::Call(6));
                        b.emit(Instruction::Drop);
                    }
                    (true, StylePropPatchMode::DynamicStyle { style_num_slot }) => {
                        let sp_cv = b.capture_parent_local(
                            self.k.style_prop,
                            "__pui_styleProp",
                            false,
                            false,
                        )?;
                        b.emit(Instruction::GetVarRef(sp_cv));
                        Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
                        b.push_i32(prop_id);
                        b.emit(Instruction::GetLocal(v_loc));
                        Self::emit_read_nums_slot(b, self.k.nums, qb_loc, style_num_slot)?;
                        b.emit(Instruction::Call(4));
                        b.emit(Instruction::Drop);
                    }
                    _ => {
                        if let Some(dh) = self.direct_host {
                            Self::emit_bump_cost(b, self.k.cost, 2, 1)?;
                            let pr_cv =
                                b.capture_parent_local(dh.prop, "__pui_h_prop", false, false)?;
                            b.emit(Instruction::GetVarRef(pr_cv));
                        } else {
                            let pr_cv =
                                b.capture_parent_local(self.k.prop, "__pui_prop", false, false)?;
                            b.emit(Instruction::GetVarRef(pr_cv));
                        }
                        Self::emit_read_nodes_slot(b, self.k.nodes, nb_loc, node_slot)?;
                        b.push_i32(prop_id);
                        b.emit(Instruction::GetLocal(v_loc));
                        b.emit(Instruction::Call(3));
                        b.emit(Instruction::Drop);
                    }
                }
                b.bind_label(same_lbl)?;
            }
        }
        Ok(())
    }

    fn emit_numeric_prop_binding(
        &mut self,
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        tex_slot: usize,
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

    fn emit_dynamic_text_children(
        &mut self,
        unit: &mut UnitEmitter,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        txt_val_slot: usize,
        children: &[FrontEndJsxChild],
        env: &mut ViewEnv,
    ) -> Result<(), String> {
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
                            let r = self.analysis().trim_ir_range(mod_id, owner_fn, raw);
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
        unit: &mut UnitEmitter,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        dh_text_loc: u16,
        chunks: &[DirectTextChunk],
        dyn_val_slots: &[usize],
        env: &mut ViewEnv,
    ) -> Result<(), String> {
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
                    DirectTextChunk::StrExpr(r) => {
                        self.emit_expr_slice(unit, is_patch, mod_id, owner_fn, r.clone(), env)?;
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let loc = b.alloc_local(None, false, false, TsTypeHint::Primitive)?;
                        b.push_str("")?;
                        b.emit(Instruction::Swap);
                        b.emit(Instruction::Add);
                        b.emit(Instruction::PutLocal(loc));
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
                                Some(DirectTextChunk::StrExpr(r)) => {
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
                                    b.push_str("")?;
                                    b.emit(Instruction::Swap);
                                    b.emit(Instruction::Add);
                                    b.emit(Instruction::PutLocal(branch_loc));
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
                                Some(DirectTextChunk::StrExpr(r)) => {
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
                                    b.push_str("")?;
                                    b.emit(Instruction::Swap);
                                    b.emit(Instruction::Add);
                                    b.emit(Instruction::PutLocal(branch_locs[slot_i]));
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
        unit: &mut UnitEmitter,
        mod_id: ModuleId,
        owner_fn: FunctionId,
        node_slot: usize,
        inner_text_slot: usize,
        disp_val_slot: usize,
        raw_val_slot: usize,
        value_attr: Option<&FrontEndJsxAttrValue>,
        placeholder_attr: Option<&FrontEndJsxAttrValue>,
        is_password: bool,
        is_disabled: bool,
        env: &mut ViewEnv,
    ) -> Result<(), String> {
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
        Ok(())
    }

    fn emit_scroll_wiring(
        &mut self,
        unit: &mut UnitEmitter,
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
        Ok(())
    }

    fn emit_attr_value_expr(
        &mut self,
        unit: &mut UnitEmitter,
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
                    let r = self.analysis().trim_ir_range(mod_id, owner_fn, raw);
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

    fn emit_bound_value(
        &mut self,
        unit: &mut UnitEmitter,
        is_patch: bool,
        bv: &BoundValue,
    ) -> Result<(), String> {
        match bv {
            BoundValue::ModelPath { steps, .. } => {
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
            BoundValue::FocusScopeLocal { scope_slot, .. } => {
                let sc_tmp = unit.focus_scope_locs[scope_slot];
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::GetLocal(sc_tmp));
            }
            BoundValue::IndexedCallerExpr {
                mod_id,
                fn_id,
                arr_range,
                idx_arg,
                env: arr_env,
            } => {
                let mut sub_env = (**arr_env).clone();
                self.emit_expr_slice(
                    unit,
                    is_patch,
                    *mod_id,
                    *fn_id,
                    arr_range.clone(),
                    &mut sub_env,
                )?;
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                b.emit(Instruction::GetArg(*idx_arg));
                b.emit(Instruction::GetArrayEl);
            }
            BoundValue::PreambleLocal {
                owner_unit_id,
                scope_id,
                ir_loc,
                ..
            } => {
                let current_uid = unit.unit_id;
                if current_uid == *owner_unit_id {
                    let (mount_loc, patch_loc) =
                        unit.ensure_preamble_unit_locs(*scope_id, *ir_loc)?;
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(Instruction::GetLocal(if is_patch {
                        patch_loc
                    } else {
                        mount_loc
                    }));
                } else {
                    let relay_bundle_loc =
                        self.preamble_relay_locs[&(*owner_unit_id, *scope_id, *ir_loc)];
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    let rcv =
                        b.capture_parent_local(relay_bundle_loc, "__pui_ploc", false, false)?;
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
                find_id,
                ..
            } => {
                let current_uid = unit.unit_id;
                let find_locs = if current_uid == *owner_unit_id {
                    Some(unit.find_unit_locs[find_id])
                } else {
                    None
                };
                let relay_idx_bundle_loc = if current_uid != *owner_unit_id {
                    self.find_relay_locs[&(*owner_unit_id, *find_id)]
                } else {
                    0
                };
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                if let Some((mount_idx_loc, patch_idx_loc)) = find_locs {
                    b.emit(Instruction::GetLocal(if is_patch {
                        patch_idx_loc
                    } else {
                        mount_idx_loc
                    }));
                } else {
                    let rcv = b.capture_parent_local(
                        relay_idx_bundle_loc,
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
            | BoundValue::HandlerLocal { .. } => {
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
        unit: &mut UnitEmitter,
        is_patch: bool,
        mod_id: ModuleId,
        arrow_fn_id: FunctionId,
        arg_bvs: &[BoundValue],
        outer_env: &ViewEnv,
    ) -> Result<(), String> {
        let mut sub_env = self
            .analysis()
            .derive_child_closure_env(mod_id, arrow_fn_id, outer_env);
        for (i, bv) in arg_bvs.iter().enumerate() {
            sub_env.args.insert(i as u16, bv.clone());
        }
        self.analysis()
            .bind_function_param_locals(mod_id, arrow_fn_id, &mut sub_env);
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
        let matched =
            {
                let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                let ops = &func.ops;
                let IrOp::Bytecode(Instruction::GetField2(kc)) = ops[cursor + 1].op else {
                    return Ok(None);
                };
                let Some(pname) = ir_const_string(func, kc) else {
                    return Ok(None);
                };
                let Some(BoundValue::PropsObject(pmap)) = self
                    .analysis()
                    .resolve_bound_value_of_slice(mod_id, fn_id, cursor..(cursor + 1), env)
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
                .analysis()
                .resolve_bound_value_of_slice(mod_id, fn_id, ar.clone(), env)
                .unwrap_or_else(|| BoundValue::CallerExpr {
                    mod_id,
                    fn_id,
                    range: ar,
                    env: Rc::new(env.clone()),
                });
            arg_bvs.push(bv);
        }
        self.emit_inline_arrow_expr(unit, is_patch, cb_mod, cb_fn, &arg_bvs, &cb_env)?;
        Ok(Some(end_pc))
    }

    fn try_emit_special_field_read(
        &mut self,
        unit: &mut UnitEmitter,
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
                find_id,
                ..
            }) = self.analysis().resolve_bound_value_of_slice(
                mod_id,
                fn_id,
                cursor..(cursor + 1),
                env,
            ) && cursor + 6 < limit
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
                        find_id,
                        fields,
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((opt_end, fm, ff, arr_range, fenv, owner_unit_id, find_id, fields)) =
            opt_chain_found
        {
            self.emit_found_linear_elem_fields(
                unit,
                is_patch,
                fm,
                ff,
                arr_range,
                &fenv,
                owner_unit_id,
                find_id,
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
            let Some(bbv) = self.analysis().resolve_bound_value_of_slice(
                mod_id,
                fn_id,
                cursor..(cursor + 1),
                env,
            ) else {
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
                find_id,
                ..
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
                    find_id,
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
            BoundValue::LocalRecord {
                owner_unit_id,
                fields,
            } => {
                let is_same_unit = unit.unit_id == owner_unit_id;
                let owner_relay = if !is_same_unit {
                    self.local_owner_inst_locs.get(&owner_unit_id).copied()
                } else {
                    None
                };
                let b = if is_patch {
                    &mut unit.patch
                } else {
                    &mut unit.mount
                };
                match fields.get(&fname) {
                    Some(LocalFieldSlot::Num { off, is_bool }) => {
                        let ln_cv =
                            b.capture_parent_local(self.k.loc_nums, "__pui_LOC_NUMS", true, false)?;
                        b.emit(Instruction::GetVarRef(ln_cv));
                        if let Some(rloc) = owner_relay {
                            let rname = format!("__pui_linst_u{owner_unit_id}");
                            let rcv = b.capture_parent_local(rloc, &rname, false, false)?;
                            let ilnb_cv = b.capture_parent_local(
                                self.k.inst_lnb,
                                "__pui_INST_LNB",
                                true,
                                false,
                            )?;
                            b.emit(Instruction::GetVarRef(ilnb_cv));
                            b.emit(Instruction::GetVarRef(rcv));
                            b.emit(Instruction::GetArrayEl);
                        } else {
                            let lnb = if is_patch { unit.p_lnb } else { unit.m_lnb };
                            b.emit(Instruction::GetLocal(lnb));
                        }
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
                        let ls_cv =
                            b.capture_parent_local(self.k.loc_strs, "__pui_LOC_STRS", true, true)?;
                        b.emit(Instruction::GetVarRef(ls_cv));
                        if let Some(rloc) = owner_relay {
                            let rname = format!("__pui_linst_u{owner_unit_id}");
                            let rcv = b.capture_parent_local(rloc, &rname, false, false)?;
                            let ilsb_cv = b.capture_parent_local(
                                self.k.inst_lsb,
                                "__pui_INST_LSB",
                                true,
                                false,
                            )?;
                            b.emit(Instruction::GetVarRef(ilsb_cv));
                            b.emit(Instruction::GetVarRef(rcv));
                            b.emit(Instruction::GetArrayEl);
                        } else {
                            let lsb = if is_patch { unit.p_lsb } else { unit.m_lsb };
                            b.emit(Instruction::GetLocal(lsb));
                        }
                        if *off > 0 {
                            b.push_i32(*off as i32);
                            b.emit(Instruction::Add);
                        }
                        b.emit(Instruction::GetArrayEl);
                    }
                    Some(LocalFieldSlot::Val { off }) => {
                        if let Some(rloc) = owner_relay {
                            let vals_cv =
                                b.capture_parent_local(self.k.vals, "__pui_VALS", true, true)?;
                            let rname = format!("__pui_linst_u{owner_unit_id}");
                            let rcv = b.capture_parent_local(rloc, &rname, false, false)?;
                            let ivb_cv = b.capture_parent_local(
                                self.k.inst_vb,
                                "__pui_INST_VB",
                                true,
                                false,
                            )?;
                            b.emit(Instruction::GetVarRef(vals_cv));
                            b.emit(Instruction::GetVarRef(ivb_cv));
                            b.emit(Instruction::GetVarRef(rcv));
                            b.emit(Instruction::GetArrayEl);
                            if *off > 0 {
                                b.push_i32(*off as i32);
                                b.emit(Instruction::Add);
                            }
                            b.emit(Instruction::GetArrayEl);
                        } else {
                            let vb = if is_patch { unit.p_vb } else { unit.m_vb };
                            Self::emit_read_vals_slot(b, self.k.vals, vb, *off)?;
                        }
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
        unit: &mut UnitEmitter,
        is_patch: bool,
        arr_mod: ModuleId,
        arr_fn: FunctionId,
        arr_range: Range<usize>,
        arr_env: &ViewEnv,
        owner_unit_id: usize,
        find_id: usize,
        fields: &[String],
    ) -> Result<(), String> {
        let current_uid = unit.unit_id;
        let find_locs = if current_uid == owner_unit_id {
            Some(unit.find_unit_locs[&find_id])
        } else {
            None
        };
        let relay_idx_bundle_loc = if current_uid != owner_unit_id {
            self.find_relay_locs[&(owner_unit_id, find_id)]
        } else {
            0
        };
        let (idx_tmp, not_found, done) = {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let it = b.alloc_local(None, false, false, TsTypeHint::Number)?;
            if let Some((mount_idx_loc, patch_idx_loc)) = find_locs {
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
            let r1 = self
                .analysis()
                .trim_ir_range(mod_id, fn_id, arg_slices[1].clone());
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

        // Loop locals (`i`, `n`, `acc`, optional `needle`)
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

    fn build_array_elem_local_read_bv_compat(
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
            env: Rc::new(nenv),
        })
    }

    /// Translate ONE `SpannedIrOp` at `op_idx` inside `(mod_id, fn_id)` into `unit.mount` or `unit.patch`.
    fn emit_single_ir_op(
        &mut self,
        unit: &mut UnitEmitter,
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
                Instruction::SetLocalUninitialized(_)
                | Instruction::CloseLocal(_)
                | Instruction::SetName(_) => {}

                Instruction::PutVarRef(cv) | Instruction::PutVarRefCheck(cv) => {
                    if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let mapped_cv = b.capture_parent_local(b_loc, &b_name, is_lex, false)?;
                        b.emit(if is_lex {
                            Instruction::PutVarRefCheck(mapped_cv)
                        } else {
                            Instruction::PutVarRef(mapped_cv)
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
                        b.emit(Instruction::PutVar(mapped_g));
                    } else {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::Drop);
                    }
                }
                Instruction::SetVarRef(cv) => {
                    if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let mapped_cv = b.capture_parent_local(b_loc, &b_name, is_lex, false)?;
                        b.emit(Instruction::SetVarRef(mapped_cv));
                    } else if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let mapped_g = b.capture_parent_global(g_cv, &gname)?;
                        b.emit(Instruction::Dup);
                        b.emit(Instruction::PutVar(mapped_g));
                    }
                }
                Instruction::PutVar(cv) | Instruction::PutVarInit(cv) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        let mapped_g = b.capture_parent_global(g_cv, &gname)?;
                        b.emit(Instruction::PutVar(mapped_g));
                    } else {
                        let b = if is_patch {
                            &mut unit.patch
                        } else {
                            &mut unit.mount
                        };
                        b.emit(Instruction::Drop);
                    }
                }
                Instruction::DeleteVar(cv) => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mapped_g = b.capture_parent_global(g_cv, &gname)?;
                        b.emit(Instruction::DeleteVar(mapped_g));
                    } else {
                        b.push_bool(false);
                    }
                }

                Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv) => {
                    if let Some(bv) = env.closures.get(&cv).cloned() {
                        self.emit_bound_value(unit, is_patch, &bv)?;
                    } else if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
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

                other if is_unindexed_stack_insn(&other) => {
                    let b = if is_patch {
                        &mut unit.patch
                    } else {
                        &mut unit.mount
                    };
                    b.emit(other);
                }
                _ => {}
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
        unit: &mut UnitEmitter,
        ir_loc: u16,
        env: &mut ViewEnv,
    ) -> Result<(u16, u16, usize, u16), String> {
        let scope_id = env.scope_id;
        let (ml, pl) = unit.ensure_preamble_unit_locs(scope_id, ir_loc)?;
        let val_off = *unit.preamble_val_offs.get(&(scope_id, ir_loc)).ok_or_else(|| {
            format!(
                "ViewEmitter: missing pre-planned val_off for preamble local (unit {}, scope {}, ir_loc {})",
                unit.unit_id, scope_id, ir_loc
            )
        })?;
        let relay_loc = *self
            .preamble_relay_locs
            .get(&(unit.unit_id, scope_id, ir_loc))
            .ok_or_else(|| {
                format!(
                    "ViewEmitter: missing pre-planned relay local for preamble local (unit {}, scope {}, ir_loc {})",
                    unit.unit_id, scope_id, ir_loc
                )
            })?;
        let scalar_kind = self
            .preamble_scalar_kinds
            .get(&(unit.unit_id, scope_id, ir_loc))
            .copied();
        env.locals.insert(
            ir_loc,
            BoundValue::PreambleLocal {
                owner_unit_id: unit.unit_id,
                scope_id,
                ir_loc,
                val_off,
                scalar_kind,
                deps_d0: BTreeSet::new(),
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
        if let Some((b_loc, is_lex)) = self
            .extra_closures
            .get(&mod_id)
            .into_iter()
            .flatten()
            .chain(
                self.tx_out
                    .extra_module_closures
                    .get(&mod_id)
                    .into_iter()
                    .flatten(),
            )
            .find_map(|(c, target)| {
                (*c == cv_idx).then_some(target).and_then(|t| match t {
                    ModuleClosureTarget::BundleLocal { local, is_lexical } => {
                        Some((*local, *is_lexical))
                    }
                    ModuleClosureTarget::Global(_) => None,
                })
            })
        {
            let name = closure_name_string(root_fn, cv.name).unwrap_or_else(|| format!("b{b_loc}"));
            return Some((b_loc, is_lex, name));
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
        unit: &mut UnitEmitter,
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
        let mut sub_env = self
            .analysis()
            .derive_child_closure_env(mod_id, child_fid, outer_env);
        for p in 0..param_cnt {
            sub_env.args.insert(
                p as u16,
                BoundValue::UnitArg {
                    arg_idx: p as u16,
                    is_string: false,
                },
            );
        }
        self.analysis()
            .bind_function_param_locals(mod_id, child_fid, &mut sub_env);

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
                IrOp::Bytecode(Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)) => {
                    let sl = if let Some(&s) = local_slots.get(&l) {
                        s
                    } else {
                        let s = cb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        local_slots.insert(l, s);
                        s
                    };
                    cb.emit(Instruction::SetLocal(sl));
                }
                IrOp::MakeClosure(c_idx) => {
                    let cfid = match self.prog.modules[mod_id].tree.functions[child_fid]
                        .constants
                        .get(c_idx as usize)
                    {
                        Some(IrConstant::Child(fid)) => Some(*fid),
                        _ => None,
                    };
                    if let Some(nested_fid) = cfid {
                        let (h_name, h_loc) = self.compile_plain_helper_closure(
                            unit, is_patch, mod_id, nested_fid, &sub_env,
                        )?;
                        let h_cv = cb.capture_parent_local(h_loc, &h_name, false, false)?;
                        cb.emit(Instruction::GetVarRef(h_cv));
                    } else {
                        cb.emit(Instruction::Undefined);
                    }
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
                            let relay_name = format!("__pui_pclos_cap_{}", self.next_aux_id);
                            self.next_aux_id += 1;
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
                            owner_unit_id,
                            scope_id,
                            ir_loc,
                            ..
                        }) => {
                            let relay_bundle_loc =
                                self.preamble_relay_locs[&(*owner_unit_id, *scope_id, *ir_loc)];
                            let rcv = cb.capture_parent_local(
                                relay_bundle_loc,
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
                IrOp::Bytecode(Instruction::PutVarRef(cv) | Instruction::PutVarRefCheck(cv)) => {
                    if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, child_fid, cv)
                    {
                        let mcv = cb.capture_parent_local(b_loc, &b_name, is_lex, false)?;
                        cb.emit(if is_lex {
                            Instruction::PutVarRefCheck(mcv)
                        } else {
                            Instruction::PutVarRef(mcv)
                        });
                    } else if let Some(gname) =
                        self.prog.resolve_fn_global_name(mod_id, child_fid, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = cb.capture_parent_global(g_cv, &gname)?;
                        cb.emit(Instruction::PutVar(mg));
                    } else {
                        cb.emit(Instruction::Drop);
                    }
                }
                IrOp::Bytecode(Instruction::SetVarRef(cv)) => {
                    if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, child_fid, cv)
                    {
                        let mcv = cb.capture_parent_local(b_loc, &b_name, is_lex, false)?;
                        cb.emit(Instruction::SetVarRef(mcv));
                    } else if let Some(gname) =
                        self.prog.resolve_fn_global_name(mod_id, child_fid, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = cb.capture_parent_global(g_cv, &gname)?;
                        cb.emit(Instruction::Dup);
                        cb.emit(Instruction::PutVar(mg));
                    }
                }
                IrOp::Bytecode(Instruction::PutVar(cv) | Instruction::PutVarInit(cv)) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, child_fid, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = cb.capture_parent_global(g_cv, &gname)?;
                        cb.emit(Instruction::PutVar(mg));
                    } else {
                        cb.emit(Instruction::Drop);
                    }
                }
                IrOp::Bytecode(Instruction::DeleteVar(cv)) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, child_fid, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = cb.capture_parent_global(g_cv, &gname)?;
                        cb.emit(Instruction::DeleteVar(mg));
                    } else {
                        cb.push_bool(false);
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
                IrOp::PushConstant(kc) | IrOp::Bytecode(Instruction::PushConst(kc)) => {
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
                IrOp::Bytecode(insn) if is_unindexed_stack_insn(&insn) => {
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
}

struct HandlerBuildStack {
    frames: Vec<StackFnBuilder>,
    /// Snapshot locals allocated in `frames[0]` right before the active top-level `FClosure`,
    /// keyed by `(0, off)` = Num cap, `(1, off)` = Bool cap, `(2, off)` = Str cap, `(3, arg_idx)` = root `Arg(arg_idx)`.
    top_closure_snaps: BTreeMap<(u8, usize), u16>,
}

impl HandlerBuildStack {
    fn new(root: StackFnBuilder) -> Self {
        Self {
            frames: vec![root],
            top_closure_snaps: BTreeMap::new(),
        }
    }

    #[inline]
    fn depth(&self) -> u16 {
        (self.frames.len() - 1) as u16
    }

    #[inline]
    fn cur(&mut self) -> &mut StackFnBuilder {
        self.frames.last_mut().expect("non-empty handler stack")
    }

    fn into_root(mut self) -> StackFnBuilder {
        debug_assert_eq!(self.frames.len(), 1);
        self.frames.pop().expect("root handler builder")
    }

    fn capture_bundle_local(
        &mut self,
        b_loc: u16,
        name: &str,
        is_lex: bool,
        is_const: bool,
    ) -> Result<u16, String> {
        let mut cv = self.frames[0].capture_parent_local(b_loc, name, is_lex, is_const)?;
        for i in 1..self.frames.len() {
            cv = self.frames[i].capture_parent_closure(cv, name, is_lex, is_const)?;
        }
        Ok(cv)
    }

    fn capture_bundle_global(&mut self, bundle_g_cv: u16, name: &str) -> Result<u16, String> {
        let mut cv = self.frames[0].capture_parent_global(bundle_g_cv, name)?;
        for i in 1..self.frames.len() {
            cv = self.frames[i].capture_parent_global(cv, name)?;
        }
        Ok(cv)
    }

    fn capture_frame_local(
        &mut self,
        frame_depth: u16,
        slot: u16,
        name: &str,
        is_lex: bool,
        is_const: bool,
    ) -> Result<u16, String> {
        let d = usize::from(frame_depth);
        let mut cv = self.frames[d + 1].capture_parent_local(slot, name, is_lex, is_const)?;
        for i in (d + 2)..self.frames.len() {
            cv = self.frames[i].capture_parent_closure(cv, name, is_lex, is_const)?;
        }
        Ok(cv)
    }

    fn emit_root_arg_read(&mut self, root_arg: u16) -> Result<(), String> {
        if self.frames.len() == 1 {
            self.frames[0].emit(Instruction::GetArg(root_arg));
            return Ok(());
        }
        let key = (3u8, usize::from(root_arg));
        let snap = if let Some(&s) = self.top_closure_snaps.get(&key) {
            s
        } else {
            let s = self.frames[0].alloc_local(None, false, false, TsTypeHint::Unknown)?;
            self.frames[0].emit(Instruction::GetArg(root_arg));
            self.frames[0].emit(Instruction::PutLocal(s));
            self.top_closure_snaps.insert(key, s);
            s
        };
        let cv = self.capture_frame_local(0, snap, "__pui_harg", false, true)?;
        self.cur().emit(Instruction::GetVarRef(cv));
        Ok(())
    }

    fn emit_handler_local_read(&mut self, frame_depth: u16, slot: u16) -> Result<(), String> {
        if frame_depth == self.depth() {
            self.cur().emit(Instruction::GetLocal(slot));
        } else {
            let cv = self.capture_frame_local(frame_depth, slot, "__pui_hloc", false, false)?;
            self.cur().emit(Instruction::GetVarRef(cv));
        }
        Ok(())
    }
}

impl<'a> ViewEmitter<'a> {
    /// Compile an event handler arrow directly as an ordinary hoisted function
    /// `__pui_h_g{group_id}_e{ev_mask}(inst, cnb, csb, lnb, lsb, a0, a1) => void`
    /// (`Implementation §2.6`, Step 7 — no `HandlerStmt` mini-language).
    fn compile_hoisted_handler_fn(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        group_id: i32,
        mod_id: ModuleId,
        arrow_fn_id: FunctionId,
        ev_mask: i32,
        outer_env: &ViewEnv,
    ) -> Result<(String, u16), String> {
        let mut h_env = self
            .analysis()
            .derive_child_closure_env(mod_id, arrow_fn_id, outer_env);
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
        self.analysis()
            .bind_function_param_locals(mod_id, arrow_fn_id, &mut h_env);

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
        let mut hbs = HandlerBuildStack::new(hb);
        let mut local_slots: BTreeMap<u16, u16> = BTreeMap::new();
        self.emit_handler_ir_slice(
            unit,
            slot_cursor,
            &mut hbs,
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
        let mut hb = hbs.into_root();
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
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        hbs: &mut HandlerBuildStack,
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
                        op_labels.entry(tu).or_insert_with(|| hbs.cur().new_label());
                    }
                }
            }
        }

        let mut idx = range.start;
        while idx < range.end {
            if let Some(&lbl) = op_labels.get(&idx) {
                hbs.cur().bind_label(lbl)?;
            }

            // 1. Direct `tx(targetSlice, ...args)` or `update(targetSlice, d => ...)` call
            if let Some(next_idx) = self.try_emit_handler_tx_call(
                unit,
                slot_cursor,
                hbs,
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
                slot_cursor,
                hbs,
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
                slot_cursor,
                hbs,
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
                && let Some(BoundValue::LocalRecord {
                    owner_unit_id,
                    fields,
                }) = self.analysis().resolve_bound_value_of_slice(
                    mod_id,
                    fn_id,
                    idx..(idx + 1),
                    h_env,
                )
                && let IrOp::Bytecode(Instruction::GetField(kc)) =
                    self.prog.modules[mod_id].tree.functions[fn_id].ops[idx + 1].op
                && let Some(fnm) =
                    ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                && let Some(slot) = fields.get(&fnm)
            {
                let owner_inst_cap = if owner_unit_id != unit.unit_id
                    && !matches!(slot, LocalFieldSlot::Val { .. })
                {
                    Some(self.capture_owner_inst_in_cap_slot(unit, slot_cursor, owner_unit_id)?)
                } else {
                    None
                };
                self.emit_handler_local_slot_read(hbs, slot, owner_inst_cap)?;
                idx += 2;
                continue;
            }

            // 5. Bound view expression / captured value read (`ModelPath`, `UnitArg`, `PropsObject.field`,
            //    `PreambleLocal`, `CallerExpr`, `Const*`, `HandlerLocal`)
            if let Some(next_idx) = self.try_emit_handler_bound_read(
                unit,
                slot_cursor,
                hbs,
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
                        hbs.emit_root_arg_read(5)?;
                    }
                    Some(BoundValue::UnitArg { arg_idx: 1001, .. }) => {
                        hbs.emit_root_arg_read(6)?;
                    }
                    Some(BoundValue::HandlerLocal { frame_depth, slot }) => {
                        hbs.emit_handler_local_read(*frame_depth, *slot)?;
                    }
                    _ => hbs.cur().emit(Instruction::Undefined),
                },
                IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) => {
                    if let Some(&sl) = local_slots.get(&l) {
                        hbs.cur().emit(Instruction::GetLocal(sl));
                    } else if let Some(BoundValue::UnitArg { arg_idx: 1000, .. }) =
                        h_env.locals.get(&l)
                    {
                        hbs.emit_root_arg_read(5)?;
                    } else if let Some(BoundValue::UnitArg { arg_idx: 1001, .. }) =
                        h_env.locals.get(&l)
                    {
                        hbs.emit_root_arg_read(6)?;
                    } else if let Some(&BoundValue::HandlerLocal { frame_depth, slot }) =
                        h_env.locals.get(&l)
                    {
                        hbs.emit_handler_local_read(frame_depth, slot)?;
                    } else {
                        hbs.cur().emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(
                    Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l)
                    | Instruction::InitializeLocal(l),
                ) => {
                    let cur_d = hbs.depth();
                    let sl = if let Some(&s) = local_slots.get(&l) {
                        s
                    } else if let Some(&BoundValue::HandlerLocal { frame_depth, slot }) =
                        h_env.locals.get(&l)
                        && frame_depth == cur_d
                    {
                        local_slots.insert(l, slot);
                        slot
                    } else {
                        let s = hbs
                            .cur()
                            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        local_slots.insert(l, s);
                        s
                    };
                    // If a local is written dynamically inside the handler body, drop any stale
                    // static binding so subsequent reads read the handler local slot.
                    h_env.locals.remove(&l);
                    hbs.cur().emit(Instruction::PutLocal(sl));
                }
                IrOp::Bytecode(Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)) => {
                    let cur_d = hbs.depth();
                    let sl = if let Some(&s) = local_slots.get(&l) {
                        s
                    } else if let Some(&BoundValue::HandlerLocal { frame_depth, slot }) =
                        h_env.locals.get(&l)
                        && frame_depth == cur_d
                    {
                        local_slots.insert(l, slot);
                        slot
                    } else {
                        let s = hbs
                            .cur()
                            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        local_slots.insert(l, s);
                        s
                    };
                    h_env.locals.remove(&l);
                    hbs.cur().emit(Instruction::SetLocal(sl));
                }
                IrOp::Bytecode(Instruction::CloseLocal(l)) => {
                    if let Some(&sl) = local_slots.get(&l) {
                        hbs.cur().emit(Instruction::CloseLocal(sl));
                    }
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    if let Some(&BoundValue::HandlerLocal { frame_depth, slot }) =
                        h_env.closures.get(&cv)
                    {
                        hbs.emit_handler_local_read(frame_depth, slot)?;
                    } else if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
                        let mcv = hbs.capture_bundle_local(b_loc, &b_name, is_lex, false)?;
                        hbs.cur().emit(if is_lex {
                            Instruction::GetVarRefCheck(mcv)
                        } else {
                            Instruction::GetVarRef(mcv)
                        });
                    } else if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hbs.capture_bundle_global(g_cv, &gname)?;
                        hbs.cur().emit(Instruction::GetVar(mg));
                    } else {
                        hbs.cur().emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(Instruction::GetVar(cv) | Instruction::GetVarUndef(cv)) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hbs.capture_bundle_global(g_cv, &gname)?;
                        hbs.cur().emit(Instruction::GetVar(mg));
                    } else {
                        hbs.cur().emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(Instruction::PutVarRef(cv) | Instruction::PutVarRefCheck(cv)) => {
                    if let Some(&BoundValue::HandlerLocal { frame_depth, slot }) =
                        h_env.closures.get(&cv)
                        && frame_depth < hbs.depth()
                    {
                        let mcv =
                            hbs.capture_frame_local(frame_depth, slot, "__pui_hloc", false, false)?;
                        hbs.cur().emit(Instruction::PutVarRef(mcv));
                    } else if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
                        let mcv = hbs.capture_bundle_local(b_loc, &b_name, is_lex, false)?;
                        hbs.cur().emit(if is_lex {
                            Instruction::PutVarRefCheck(mcv)
                        } else {
                            Instruction::PutVarRef(mcv)
                        });
                    } else if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hbs.capture_bundle_global(g_cv, &gname)?;
                        hbs.cur().emit(Instruction::PutVar(mg));
                    } else {
                        hbs.cur().emit(Instruction::Drop);
                    }
                }
                IrOp::Bytecode(Instruction::SetVarRef(cv)) => {
                    if let Some(&BoundValue::HandlerLocal { frame_depth, slot }) =
                        h_env.closures.get(&cv)
                        && frame_depth < hbs.depth()
                    {
                        let mcv =
                            hbs.capture_frame_local(frame_depth, slot, "__pui_hloc", false, false)?;
                        hbs.cur().emit(Instruction::SetVarRef(mcv));
                    } else if let Some((b_loc, is_lex, b_name)) =
                        self.resolve_closure_to_bundle_local(mod_id, fn_id, cv)
                    {
                        let mcv = hbs.capture_bundle_local(b_loc, &b_name, is_lex, false)?;
                        hbs.cur().emit(Instruction::SetVarRef(mcv));
                    } else if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv)
                    {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hbs.capture_bundle_global(g_cv, &gname)?;
                        hbs.cur().emit(Instruction::Dup);
                        hbs.cur().emit(Instruction::PutVar(mg));
                    }
                }
                IrOp::Bytecode(Instruction::PutVar(cv) | Instruction::PutVarInit(cv)) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hbs.capture_bundle_global(g_cv, &gname)?;
                        hbs.cur().emit(Instruction::PutVar(mg));
                    } else {
                        hbs.cur().emit(Instruction::Drop);
                    }
                }
                IrOp::Bytecode(Instruction::DeleteVar(cv)) => {
                    if let Some(gname) = self.prog.resolve_fn_global_name(mod_id, fn_id, cv) {
                        let g_cv = self.linker.ensure_global(&gname)?;
                        let mg = hbs.capture_bundle_global(g_cv, &gname)?;
                        hbs.cur().emit(Instruction::DeleteVar(mg));
                    } else {
                        hbs.cur().push_bool(false);
                    }
                }
                IrOp::MakeClosure(c_idx) => {
                    let cfid = match self.prog.modules[mod_id].tree.functions[fn_id]
                        .constants
                        .get(c_idx as usize)
                    {
                        Some(IrConstant::Child(fid)) => Some(*fid),
                        _ => None,
                    };
                    if let Some(child_fid) = cfid {
                        let parent_depth = hbs.depth();
                        if parent_depth == 0 {
                            hbs.top_closure_snaps.clear();
                        }
                        let mut parent_env_for_child = h_env.clone();
                        for (&orig_l, &sl) in local_slots.iter() {
                            parent_env_for_child.locals.insert(
                                orig_l,
                                BoundValue::HandlerLocal {
                                    frame_depth: parent_depth,
                                    slot: sl,
                                },
                            );
                        }
                        let mut child_env = self.analysis().derive_child_closure_env(
                            mod_id,
                            child_fid,
                            &parent_env_for_child,
                        );
                        child_env.in_handler_closure = true;

                        let child_depth = parent_depth + 1;
                        let c_name = format!("__pui_hclos_m{mod_id}_f{child_fid}_d{child_depth}");
                        let mut cb = StackFnBuilder::new(Some(&c_name));
                        let param_cnt = self.prog.modules[mod_id].tree.functions[child_fid]
                            .parameters
                            .len();
                        for p in 0..param_cnt {
                            cb.add_param(&format!("a{p}"), TsTypeHint::Unknown)?;
                            let ploc = cb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                            cb.emit(Instruction::GetArg(p as u16));
                            cb.emit(Instruction::PutLocal(ploc));
                            child_env.args.insert(
                                p as u16,
                                BoundValue::HandlerLocal {
                                    frame_depth: child_depth,
                                    slot: ploc,
                                },
                            );
                        }
                        self.analysis().bind_function_param_locals(
                            mod_id,
                            child_fid,
                            &mut child_env,
                        );

                        hbs.frames.push(cb);
                        let child_len = self.prog.modules[mod_id].tree.functions[child_fid]
                            .ops
                            .len();
                        let mut child_locals = BTreeMap::new();
                        self.emit_handler_ir_slice(
                            unit,
                            slot_cursor,
                            hbs,
                            mod_id,
                            child_fid,
                            0..child_len,
                            &mut child_env,
                            &mut child_locals,
                            ev_mask,
                            None,
                            None,
                            depth + 1,
                        )?;
                        let mut finished_cb = hbs.frames.pop().expect("nested handler frame");
                        finished_cb.emit(Instruction::Undefined);
                        finished_cb.emit(Instruction::Return);
                        let uf = finished_cb.finish("__pui_hclosure.ts", self.schemas.clone())?;
                        let child_const = hbs.cur().add_child(uf)?;
                        hbs.cur().emit(Instruction::FClosure(child_const));
                    } else {
                        hbs.cur().emit(Instruction::Undefined);
                    }
                }
                IrOp::Bytecode(Instruction::GetField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hbs.cur().get_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::GetField2(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hbs.cur().get_field2(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::PutField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hbs.cur().put_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::DefineField(kc)) => {
                    if let Some(fnm) =
                        ir_const_string(&self.prog.modules[mod_id].tree.functions[fn_id], kc)
                    {
                        hbs.cur().define_field(&fnm)?;
                    }
                }
                IrOp::Bytecode(Instruction::Return) => {
                    if let Some((ret_lbl, ret_loc)) = inline_ret {
                        hbs.cur().emit(Instruction::PutLocal(ret_loc));
                        hbs.cur().emit_jump(JumpOp::Goto, ret_lbl);
                    } else {
                        hbs.cur().emit(Instruction::Return);
                    }
                }
                IrOp::Bytecode(Instruction::IfFalse(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        hbs.cur().emit_jump(JumpOp::IfFalse, lbl);
                    }
                }
                IrOp::Bytecode(Instruction::IfTrue(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        hbs.cur().emit_jump(JumpOp::IfTrue, lbl);
                    }
                }
                IrOp::Bytecode(Instruction::Goto(t)) => {
                    if let Some(&lbl) = op_labels.get(&(t as usize)) {
                        hbs.cur().emit_jump(JumpOp::Goto, lbl);
                    }
                }
                IrOp::TemplateCall {
                    argument_count,
                    method: _,
                } => {
                    hbs.cur()
                        .emit(Instruction::CallMethod(argument_count as u16));
                }
                IrOp::PushConstant(kc) | IrOp::Bytecode(Instruction::PushConst(kc)) => {
                    match &self.prog.modules[mod_id].tree.functions[fn_id].constants[kc as usize] {
                        IrConstant::Primitive(PrimitiveValue::String(s))
                        | IrConstant::AtomString(s) => {
                            hbs.cur().push_str(&s.to_utf8_lossy())?;
                        }
                        IrConstant::Primitive(PrimitiveValue::Float(f)) => {
                            hbs.cur().push_f64(*f)?
                        }
                        IrConstant::Primitive(PrimitiveValue::Int(n)) => hbs.cur().push_i32(*n),
                        _ => hbs.cur().emit(Instruction::Undefined),
                    }
                }
                IrOp::LeaveScope(scope) => {
                    let func = &self.prog.modules[mod_id].tree.functions[fn_id];
                    if let Some(sc) = func.scopes.get(scope.index()) {
                        for &bid in sc.bindings.iter().rev() {
                            if let Some(b) = func.bindings.get(bid.0)
                                && matches!(
                                    b.kind,
                                    crate::engine::compiler::model::bindings::BindingKind::Lexical { .. }
                                        | crate::engine::compiler::model::bindings::BindingKind::WithObject
                                )
                                && let BindingStorage::Local(orig_l) = b.storage
                                && let Some(&sl) = local_slots.get(&orig_l)
                            {
                                hbs.cur().emit(Instruction::CloseLocal(sl));
                            }
                        }
                    }
                }
                IrOp::Bytecode(insn) if is_unindexed_stack_insn(&insn) => {
                    hbs.cur().emit(insn);
                }
                _ => {}
            }
            idx += 1;
        }

        if let Some(&lbl) = op_labels.get(&range.end) {
            hbs.cur().bind_label(lbl)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_tx_call(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        hbs: &mut HandlerBuildStack,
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
        let target_bv = self.analysis().resolve_bound_value_of_slice(
            mod_id,
            fn_id,
            arg_slices[0].clone(),
            h_env,
        );
        let (lens_id, row_key_cap, extra_outer_key_caps) = self.resolve_handler_target_lens(
            unit,
            slot_cursor,
            target_bv.as_ref(),
            &txm.slice_type,
        )?;

        // Check whether every user payload argument is a flat scalar matching `tx.rs` (`__pui_step_one`)!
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
            // Evaluate all user payload expressions FIRST (into locals) so nested calls or
            // arbitrary expressions never interleave with the AOT message builder!
            let mut arg_locals = Vec::with_capacity(scalar_kinds.len());
            for (ai, ar) in arg_slices[1..argc].iter().enumerate() {
                let sk = scalar_kinds[ai];
                let tmp = hbs
                    .cur()
                    .alloc_local(None, false, false, TsTypeHint::Unknown)?;
                self.emit_handler_ir_slice(
                    unit,
                    slot_cursor,
                    hbs,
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
                hbs.cur().emit(Instruction::PutLocal(tmp));
                arg_locals.push((sk, tmp));
            }

            let bam_cv = hbs.capture_bundle_local(
                self.k.begin_aot_msg,
                "__pui_beginAotMessage",
                false,
                false,
            )?;
            let cam_cv = hbs.capture_bundle_local(
                self.k.commit_aot_msg,
                "__pui_commitAotMessage",
                false,
                false,
            )?;
            let as_loc = hbs
                .cur()
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            hbs.cur().emit(Instruction::GetVarRef(bam_cv));
            hbs.cur().emit(Instruction::Call(0));
            hbs.cur().emit(Instruction::PutLocal(as_loc));

            for (sk, tmp) in &arg_locals {
                let (pfn_loc, pfn_name) = match sk {
                    FlatScalarKind::Number => (self.k.push_arg_num, "__pui_pushArgNum"),
                    FlatScalarKind::Boolean => (self.k.push_arg_bool, "__pui_pushArgBool"),
                    FlatScalarKind::String => (self.k.push_arg_str, "__pui_pushArgStr"),
                };
                let pcv = hbs.capture_bundle_local(pfn_loc, pfn_name, false, false)?;
                hbs.cur().emit(Instruction::GetVarRef(pcv));
                hbs.cur().emit(Instruction::GetLocal(*tmp));
                hbs.cur().emit(Instruction::Call(1));
                hbs.cur().emit(Instruction::Drop);
            }
            for (sk, cap_off) in &extra_outer_key_caps {
                let (pfn_loc, pfn_name) = match sk {
                    FlatScalarKind::Number => (self.k.push_arg_num, "__pui_pushArgNum"),
                    FlatScalarKind::Boolean => (self.k.push_arg_bool, "__pui_pushArgBool"),
                    FlatScalarKind::String => (self.k.push_arg_str, "__pui_pushArgStr"),
                };
                let pcv = hbs.capture_bundle_local(pfn_loc, pfn_name, false, false)?;
                hbs.cur().emit(Instruction::GetVarRef(pcv));
                self.emit_handler_cap_slot_read(hbs, *sk, *cap_off)?;
                hbs.cur().emit(Instruction::Call(1));
                hbs.cur().emit(Instruction::Drop);
            }

            hbs.cur().emit(Instruction::GetVarRef(cam_cv));
            hbs.cur().push_i32(i32::from(txm.tx_id));
            hbs.cur().push_i32(i32::from(lens_id));
            match row_key_cap {
                Some((false, off)) => {
                    self.emit_handler_cap_slot_read(hbs, FlatScalarKind::Number, off)?;
                    hbs.cur().push_str("")?;
                }
                Some((true, off)) => {
                    hbs.cur().push_i32(0);
                    self.emit_handler_cap_slot_read(hbs, FlatScalarKind::String, off)?;
                }
                None => {
                    hbs.cur().push_i32(0);
                    hbs.cur().push_str("")?;
                }
            }
            hbs.cur().emit(Instruction::GetLocal(as_loc));
            hbs.cur()
                .push_i32((arg_locals.len() + extra_outer_key_caps.len()) as i32);
            hbs.cur().emit(Instruction::Call(6));
            hbs.cur().emit(Instruction::Drop);
        } else {
            let uses_handler_runtime = h_env.in_handler_closure
                || arg_slices[1..argc].iter().any(|ar| {
                    self.analysis()
                        .slice_uses_handler_event_arg(mod_id, fn_id, ar.clone(), h_env)
                        || self.analysis().slice_uses_handler_local(
                            mod_id,
                            fn_id,
                            ar.clone(),
                            h_env,
                        )
                        || self.prog.modules[mod_id].tree.functions[fn_id].ops[ar.clone()]
                            .iter()
                            .any(|s| {
                                matches!(
                                    s.op,
                                    IrOp::Bytecode(
                                        Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)
                                    ) if local_slots.contains_key(&l)
                                )
                            })
                });
            if uses_handler_runtime {
                let disp_cv = hbs.capture_bundle_local(
                    self.k.dispatch_generic,
                    "__pui_dispatch",
                    false,
                    false,
                )?;
                hbs.cur().emit(Instruction::GetVarRef(disp_cv));
                hbs.cur().push_i32(i32::from(txm.tx_id));
                hbs.cur().emit(Instruction::ArrayFrom(0));
                for ar in &arg_slices[1..argc] {
                    self.emit_handler_ir_slice(
                        unit,
                        slot_cursor,
                        hbs,
                        mod_id,
                        fn_id,
                        ar.clone(),
                        h_env,
                        local_slots,
                        ev_mask,
                        None,
                        None,
                        depth + 1,
                    )?;
                }
                hbs.cur().emit(Instruction::ArrayFrom(user_argc as u16));
                hbs.cur().emit(Instruction::Call(3));
                hbs.cur().emit(Instruction::Drop);
            } else {
                // Non-scalar (`FlatRecord`, e.g. `{ x: 1, y: 2 }` or `Result`): synthesize a zero-capture
                // argument-builder function and dispatch via `__pui_dispatch`!
                let (fb_name, fb_loc) = self.synthesize_handler_complex_args_fn(
                    unit,
                    slot_cursor,
                    mod_id,
                    fn_id,
                    &arg_slices[1..],
                    h_env,
                )?;
                let disp_cv = hbs.capture_bundle_local(
                    self.k.dispatch_generic,
                    "__pui_dispatch",
                    false,
                    false,
                )?;
                let fb_cv = hbs.capture_bundle_local(fb_loc, &fb_name, false, false)?;
                hbs.cur().emit(Instruction::GetVarRef(disp_cv));
                hbs.cur().push_i32(i32::from(txm.tx_id));
                hbs.cur().emit(Instruction::ArrayFrom(0));
                hbs.cur().emit(Instruction::GetVarRef(fb_cv));
                hbs.emit_root_arg_read(0)?; // `inst`
                hbs.cur().emit(Instruction::Call(1));
                hbs.cur().emit(Instruction::Call(3));
                hbs.cur().emit(Instruction::Drop);
            }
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
            hbs.cur().emit(Instruction::Undefined);
            Ok(Some(call_pc + 1))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_callback_call(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        hbs: &mut HandlerBuildStack,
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
                && let Some(BoundValue::PropsObject(pmap)) = self
                    .analysis()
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
                .analysis()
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
                hbs.cur().emit(Instruction::Undefined);
            }
            return Ok(Some(call_pc + 1 + usize::from(consume_drop)));
        };

        // Bind callback arguments: symbolic view values (`ModelPath`, `LocalRecord`, `PropsObject`,
        // `CallbackArrow`, constants) pass symbolically so `tx(r)` lens resolution still sees them;
        // runtime expressions (including event args, arithmetic, local reads) evaluate into handler locals!
        let mut sub_h_env = self
            .analysis()
            .derive_child_closure_env(cb_mod, cb_fn, &cb_env);
        sub_h_env.in_handler_closure = h_env.in_handler_closure;
        let cur_depth = hbs.depth();
        for (ai, ar) in arg_slices.iter().enumerate() {
            let trimmed = self.analysis().trim_ir_range(mod_id, fn_id, ar.clone());
            let symbolic = self
                .analysis()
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
                let arg_loc = hbs
                    .cur()
                    .alloc_local(None, false, false, TsTypeHint::Unknown)?;
                self.emit_handler_ir_slice(
                    unit,
                    slot_cursor,
                    hbs,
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
                hbs.cur().emit(Instruction::PutLocal(arg_loc));
                sub_h_env.args.insert(
                    ai as u16,
                    BoundValue::HandlerLocal {
                        frame_depth: cur_depth,
                        slot: arg_loc,
                    },
                );
            }
        }
        self.analysis()
            .bind_function_param_locals(cb_mod, cb_fn, &mut sub_h_env);

        let ret_lbl = hbs.cur().new_label();
        let ret_loc = hbs
            .cur()
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        hbs.cur().emit(Instruction::Undefined);
        hbs.cur().emit(Instruction::PutLocal(ret_loc));

        let cb_len = self.prog.modules[cb_mod].tree.functions[cb_fn].ops.len();
        let mut sub_locals: BTreeMap<u16, u16> = BTreeMap::new();
        self.emit_handler_ir_slice(
            unit,
            slot_cursor,
            hbs,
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
        hbs.cur().bind_label(ret_lbl)?;

        if !consume_drop {
            hbs.cur().emit(Instruction::GetLocal(ret_loc));
        }
        Ok(Some(call_pc + 1 + usize::from(consume_drop)))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_local_write(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        hbs: &mut HandlerBuildStack,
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
        let (owner_unit_id, base_fields) = {
            let Some(BoundValue::LocalRecord {
                owner_unit_id,
                fields,
            }) = self.analysis().resolve_bound_value_of_slice(
                mod_id,
                fn_id,
                cursor..(cursor + 1),
                h_env,
            )
            else {
                return Ok(None);
            };
            (owner_unit_id, fields)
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
            let owner_inst_cap = if owner_unit_id != unit.unit_id {
                Some(self.capture_owner_inst_in_cap_slot(unit, slot_cursor, owner_unit_id)?)
            } else {
                None
            };
            let old_tmp = hbs
                .cur()
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            let new_tmp = hbs
                .cur()
                .alloc_local(None, false, false, TsTypeHint::Number)?;
            self.emit_handler_local_slot_read(hbs, slot, owner_inst_cap)?;
            hbs.cur().emit(Instruction::PutLocal(old_tmp));
            hbs.cur().emit(Instruction::GetLocal(old_tmp));
            hbs.cur().push_i32(1);
            hbs.cur().emit(if is_inc {
                Instruction::Add
            } else {
                Instruction::Sub
            });
            hbs.cur().emit(Instruction::PutLocal(new_tmp));
            self.emit_handler_local_slot_write(hbs, *off, false, new_tmp, owner_inst_cap)?;
            if !has_drop {
                hbs.cur().emit(Instruction::GetLocal(old_tmp));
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

        let owner_inst_cap = if owner_unit_id != unit.unit_id {
            Some(self.capture_owner_inst_in_cap_slot(unit, slot_cursor, owner_unit_id)?)
        } else {
            None
        };

        if is_compound {
            // Push the current local slot value, then emit `<modify>` ops directly on top of it!
            self.emit_handler_local_slot_read(hbs, slot, owner_inst_cap)?;
            self.emit_handler_ir_slice(
                unit,
                slot_cursor,
                hbs,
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
                slot_cursor,
                hbs,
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

        let val_tmp = hbs
            .cur()
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        hbs.cur().emit(Instruction::PutLocal(val_tmp));
        self.emit_handler_local_slot_write(hbs, off, is_str, val_tmp, owner_inst_cap)?;
        if !has_drop {
            hbs.cur().emit(Instruction::GetLocal(val_tmp));
        }
        Ok(Some(stmt_end))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_handler_bound_read(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        hbs: &mut HandlerBuildStack,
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
        if is_ident_start {
            if let IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) =
                self.prog.modules[mod_id].tree.functions[fn_id].ops[cursor].op
                && local_slots.contains_key(&l)
            {
                return Ok(None);
            }
            if let Some(single_bv) = self.analysis().resolve_bound_value_of_slice(
                mod_id,
                fn_id,
                cursor..(cursor + 1),
                h_env,
            ) {
                match single_bv {
                    BoundValue::UnitArg { arg_idx: 1000, .. } => {
                        hbs.emit_root_arg_read(5)?;
                        return Ok(Some(cursor + 1));
                    }
                    BoundValue::UnitArg { arg_idx: 1001, .. } => {
                        hbs.emit_root_arg_read(6)?;
                        return Ok(Some(cursor + 1));
                    }
                    BoundValue::HandlerLocal { frame_depth, slot } => {
                        hbs.emit_handler_local_read(frame_depth, slot)?;
                        return Ok(Some(cursor + 1));
                    }
                    BoundValue::CallerExpr {
                        mod_id: cm,
                        fn_id: cf,
                        range: cr,
                        env: cenv,
                    } => {
                        let mut sub_env = (*cenv).clone();
                        if self.analysis().slice_uses_handler_event_arg(
                            cm,
                            cf,
                            cr.clone(),
                            &sub_env,
                        ) || self.analysis().slice_uses_handler_local(
                            cm,
                            cf,
                            cr.clone(),
                            &sub_env,
                        ) {
                            let mut sub_locals = BTreeMap::new();
                            self.emit_handler_ir_slice(
                                unit,
                                slot_cursor,
                                hbs,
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
                            return Ok(Some(cursor + 1));
                        }
                    }
                    _ => {}
                }
            }
        }

        let matched_slice = self.analysis().match_pure_total_handler_scalar_slice(
            self.summaries,
            mod_id,
            fn_id,
            cursor,
            limit,
            h_env,
            &|l| local_slots.contains_key(&l),
            &|pc| op_labels.contains_key(&pc),
            expected_kind,
        );
        if let Some((slice_end, sk)) = matched_slice {
            let cap_off = self.capture_handler_expr_in_slot(
                unit,
                slot_cursor,
                mod_id,
                fn_id,
                cursor..slice_end,
                sk,
                h_env,
            )?;
            self.emit_handler_cap_slot_read(hbs, sk, cap_off)?;
            return Ok(Some(slice_end));
        }

        if is_ident_start
            && let Some((chain_end, const_bv)) = self.analysis().resolve_static_const_bound_chain(
                mod_id,
                fn_id,
                cursor,
                limit,
                h_env,
                &|pc| op_labels.contains_key(&pc),
            )
        {
            match const_bv {
                BoundValue::ConstNum(n) => hbs.cur().push_f64(n)?,
                BoundValue::ConstBool(v) => hbs.cur().push_bool(v),
                BoundValue::ConstStr(s) => hbs.cur().push_str(&s)?,
                BoundValue::ConstUndefined => hbs.cur().emit(Instruction::Undefined),
                _ => unreachable!(),
            }
            return Ok(Some(chain_end));
        }

        Ok(None)
    }

    fn capture_handler_expr_in_slot(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        mod_id: ModuleId,
        fn_id: FunctionId,
        range: Range<usize>,
        kind: FlatScalarKind,
        h_env: &mut ViewEnv,
    ) -> Result<usize, String> {
        match kind {
            FlatScalarKind::String => {
                let cap_off = slot_cursor.next_cap_str()?;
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
                let cap_off = slot_cursor.next_cap_num()?;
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
                let cap_off = slot_cursor.next_cap_num()?;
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

    fn emit_raw_cap_slot_read_in_root(
        &self,
        f0: &mut StackFnBuilder,
        kind: FlatScalarKind,
        off: usize,
    ) -> Result<(), String> {
        match kind {
            FlatScalarKind::Number => {
                let cn_cv =
                    f0.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
                f0.emit(Instruction::GetVarRef(cn_cv));
                f0.emit(Instruction::GetArg(1)); // `cnb`
                if off > 0 {
                    f0.push_i32(off as i32);
                    f0.emit(Instruction::Add);
                }
                f0.emit(Instruction::GetArrayEl);
            }
            FlatScalarKind::Boolean => {
                let cn_cv =
                    f0.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
                f0.emit(Instruction::GetVarRef(cn_cv));
                f0.emit(Instruction::GetArg(1)); // `cnb`
                if off > 0 {
                    f0.push_i32(off as i32);
                    f0.emit(Instruction::Add);
                }
                f0.emit(Instruction::GetArrayEl);
                f0.push_i32(0);
                f0.emit(Instruction::StrictNeq);
            }
            FlatScalarKind::String => {
                let cs_cv =
                    f0.capture_parent_local(self.k.cap_strs, "__pui_CAP_STRS", true, true)?;
                f0.emit(Instruction::GetVarRef(cs_cv));
                f0.emit(Instruction::GetArg(2)); // `csb`
                if off > 0 {
                    f0.push_i32(off as i32);
                    f0.emit(Instruction::Add);
                }
                f0.emit(Instruction::GetArrayEl);
            }
        }
        Ok(())
    }

    fn emit_handler_cap_slot_read(
        &self,
        hbs: &mut HandlerBuildStack,
        kind: FlatScalarKind,
        off: usize,
    ) -> Result<(), String> {
        if hbs.frames.len() == 1 {
            return self.emit_raw_cap_slot_read_in_root(&mut hbs.frames[0], kind, off);
        }
        let tag = match kind {
            FlatScalarKind::Number => 0u8,
            FlatScalarKind::Boolean => 1u8,
            FlatScalarKind::String => 2u8,
        };
        let key = (tag, off);
        let snap = if let Some(&s) = hbs.top_closure_snaps.get(&key) {
            s
        } else {
            let s = hbs.frames[0].alloc_local(None, false, false, TsTypeHint::Unknown)?;
            self.emit_raw_cap_slot_read_in_root(&mut hbs.frames[0], kind, off)?;
            hbs.frames[0].emit(Instruction::PutLocal(s));
            hbs.top_closure_snaps.insert(key, s);
            s
        };
        let cv = hbs.capture_frame_local(0, snap, "__pui_hcap", false, true)?;
        hbs.cur().emit(Instruction::GetVarRef(cv));
        Ok(())
    }

    fn capture_owner_inst_in_cap_slot(
        &self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        owner_unit_id: usize,
    ) -> Result<usize, String> {
        let cap_off = slot_cursor.next_cap_num()?;
        let r_loc = self
            .local_owner_inst_locs
            .get(&owner_unit_id)
            .copied()
            .ok_or_else(|| {
                format!("ViewEmitter: missing local_owner_inst_locs for unit {owner_unit_id}")
            })?;
        let rname = format!("__pui_linst_u{owner_unit_id}");
        for is_patch in [false, true] {
            let b = if is_patch {
                &mut unit.patch
            } else {
                &mut unit.mount
            };
            let cnb = if is_patch { unit.p_cnb } else { unit.m_cnb };
            let cn_cv = b.capture_parent_local(self.k.cap_nums, "__pui_CAP_NUMS", true, false)?;
            let rcv = b.capture_parent_local(r_loc, &rname, false, false)?;
            b.emit(Instruction::GetVarRef(cn_cv));
            b.emit(Instruction::GetLocal(cnb));
            if cap_off > 0 {
                b.push_i32(cap_off as i32);
                b.emit(Instruction::Add);
            }
            b.emit(Instruction::GetVarRef(rcv));
            b.emit(Instruction::PutArrayEl);
        }
        Ok(cap_off)
    }

    fn emit_handler_local_slot_read(
        &self,
        hbs: &mut HandlerBuildStack,
        slot: &LocalFieldSlot,
        owner_inst_cap: Option<usize>,
    ) -> Result<(), String> {
        match slot {
            LocalFieldSlot::Num { off, is_bool } => {
                let ln_cv =
                    hbs.capture_bundle_local(self.k.loc_nums, "__pui_LOC_NUMS", true, false)?;
                hbs.cur().emit(Instruction::GetVarRef(ln_cv));
                if let Some(cap_off) = owner_inst_cap {
                    let ilnb_cv =
                        hbs.capture_bundle_local(self.k.inst_lnb, "__pui_INST_LNB", true, false)?;
                    hbs.cur().emit(Instruction::GetVarRef(ilnb_cv));
                    self.emit_handler_cap_slot_read(hbs, FlatScalarKind::Number, cap_off)?;
                    hbs.cur().emit(Instruction::GetArrayEl);
                } else {
                    hbs.emit_root_arg_read(3)?; // `lnb`
                }
                if *off > 0 {
                    hbs.cur().push_i32(*off as i32);
                    hbs.cur().emit(Instruction::Add);
                }
                hbs.cur().emit(Instruction::GetArrayEl);
                if *is_bool {
                    hbs.cur().push_i32(0);
                    hbs.cur().emit(Instruction::StrictNeq);
                }
            }
            LocalFieldSlot::Str { off } => {
                let ls_cv =
                    hbs.capture_bundle_local(self.k.loc_strs, "__pui_LOC_STRS", true, true)?;
                hbs.cur().emit(Instruction::GetVarRef(ls_cv));
                if let Some(cap_off) = owner_inst_cap {
                    let ilsb_cv =
                        hbs.capture_bundle_local(self.k.inst_lsb, "__pui_INST_LSB", true, false)?;
                    hbs.cur().emit(Instruction::GetVarRef(ilsb_cv));
                    self.emit_handler_cap_slot_read(hbs, FlatScalarKind::Number, cap_off)?;
                    hbs.cur().emit(Instruction::GetArrayEl);
                } else {
                    hbs.emit_root_arg_read(4)?; // `lsb`
                }
                if *off > 0 {
                    hbs.cur().push_i32(*off as i32);
                    hbs.cur().emit(Instruction::Add);
                }
                hbs.cur().emit(Instruction::GetArrayEl);
            }
            LocalFieldSlot::Val { .. } => {
                hbs.cur().emit(Instruction::Undefined);
            }
        }
        Ok(())
    }

    fn emit_handler_local_slot_write(
        &self,
        hbs: &mut HandlerBuildStack,
        off: usize,
        is_str: bool,
        val_tmp: u16,
        owner_inst_cap: Option<usize>,
    ) -> Result<(), String> {
        if is_str {
            let ls_cv = hbs.capture_bundle_local(self.k.loc_strs, "__pui_LOC_STRS", true, true)?;
            hbs.cur().emit(Instruction::GetVarRef(ls_cv));
            if let Some(cap_off) = owner_inst_cap {
                let ilsb_cv =
                    hbs.capture_bundle_local(self.k.inst_lsb, "__pui_INST_LSB", true, false)?;
                hbs.cur().emit(Instruction::GetVarRef(ilsb_cv));
                self.emit_handler_cap_slot_read(hbs, FlatScalarKind::Number, cap_off)?;
                hbs.cur().emit(Instruction::GetArrayEl);
            } else {
                hbs.emit_root_arg_read(4)?; // `lsb`
            }
            if off > 0 {
                hbs.cur().push_i32(off as i32);
                hbs.cur().emit(Instruction::Add);
            }
            hbs.cur().emit(Instruction::GetLocal(val_tmp));
            hbs.cur().push_str("")?;
            hbs.cur().emit(Instruction::Add);
            hbs.cur().emit(Instruction::PutArrayEl);
        } else {
            let ln_cv = hbs.capture_bundle_local(self.k.loc_nums, "__pui_LOC_NUMS", true, false)?;
            hbs.cur().emit(Instruction::GetVarRef(ln_cv));
            if let Some(cap_off) = owner_inst_cap {
                let ilnb_cv =
                    hbs.capture_bundle_local(self.k.inst_lnb, "__pui_INST_LNB", true, false)?;
                hbs.cur().emit(Instruction::GetVarRef(ilnb_cv));
                self.emit_handler_cap_slot_read(hbs, FlatScalarKind::Number, cap_off)?;
                hbs.cur().emit(Instruction::GetArrayEl);
            } else {
                hbs.emit_root_arg_read(3)?; // `lnb`
            }
            if off > 0 {
                hbs.cur().push_i32(off as i32);
                hbs.cur().emit(Instruction::Add);
            }
            hbs.cur().emit(Instruction::GetLocal(val_tmp));
            hbs.cur().emit(Instruction::Plus);
            hbs.cur().emit(Instruction::PutArrayEl);
        }
        let mld_cv = hbs.capture_bundle_local(
            self.k.mark_local_dirty,
            "__pui_markLocalDirty",
            false,
            false,
        )?;
        hbs.cur().emit(Instruction::GetVarRef(mld_cv));
        if let Some(cap_off) = owner_inst_cap {
            self.emit_handler_cap_slot_read(hbs, FlatScalarKind::Number, cap_off)?;
        } else {
            hbs.emit_root_arg_read(0)?; // `inst`
        }
        hbs.cur().push_i32(1);
        hbs.cur().emit(Instruction::Call(2));
        hbs.cur().emit(Instruction::Drop);
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn resolve_handler_target_lens(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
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
                    let cap_off = slot_cursor.next_cap_str()?;
                    self.emit_capture_row_key_str(unit, &arr_chain, idx_arg, kfield, cap_off)?;
                    return Ok((lid, Some((true, cap_off)), Vec::new()));
                }
                let cap_off = slot_cursor.next_cap_num()?;
                self.emit_capture_row_key_num(unit, &arr_chain, idx_arg, kfield, cap_off)?;
                return Ok((lid, Some((false, cap_off)), Vec::new()));
            }
            let lid = self
                .lenses
                .intern(LensKind::ArrayRowByIndex { arr_chain }, slice_ty);
            let cap_off = slot_cursor.next_cap_num()?;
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
                        let cap_off = slot_cursor.next_cap_str()?;
                        self.emit_capture_steps_key_str(unit, psteps, kfield, cap_off)?;
                        if is_last {
                            inner_row_key = Some((true, cap_off));
                        } else {
                            extra_outer_keys.push((FlatScalarKind::String, cap_off));
                        }
                    } else {
                        let cap_off = slot_cursor.next_cap_num()?;
                        self.emit_capture_steps_key_num(unit, psteps, kfield, cap_off)?;
                        if is_last {
                            inner_row_key = Some((false, cap_off));
                        } else {
                            extra_outer_keys.push((FlatScalarKind::Number, cap_off));
                        }
                    }
                } else {
                    let cap_off = slot_cursor.next_cap_num()?;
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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
        unit: &mut UnitEmitter,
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

    fn synthesize_handler_complex_args_fn(
        &mut self,
        unit: &mut UnitEmitter,
        slot_cursor: &mut HandlerSlotCursor,
        mod_id: ModuleId,
        fn_id: FunctionId,
        arg_slices: &[Range<usize>],
        h_env: &mut ViewEnv,
    ) -> Result<(String, u16), String> {
        let val_slot = slot_cursor.next_val()?;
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
                &mut self.next_aux_id,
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
        let cb_range =
            self.analysis()
                .trim_ir_range(mod_id, fn_id, arg_slices[handler_arg_idx].clone());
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
                let cap_name = format!("__pui_subcap_{}", self.next_aux_id);
                self.next_aux_id += 1;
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

/// Returns `true` iff `insn` carries no `FunctionIr`-specific constant-pool index, local slot,
/// argument slot, closure-variable slot, or raw PC jump target (cf. `emitter.rs::relocate_instruction`).
fn is_unindexed_stack_insn(insn: &Instruction) -> bool {
    !matches!(
        insn,
        Instruction::PushConst(_)
            | Instruction::FClosure(_)
            | Instruction::RegExp(_)
            | Instruction::SetName(_)
            | Instruction::ThrowReadOnly(_)
            | Instruction::ThrowRedeclaration(_)
            | Instruction::GetRefValue(_)
            | Instruction::GetRefValueUndef(_)
            | Instruction::PutRefValue(_)
            | Instruction::GetField(_)
            | Instruction::GetField2(_)
            | Instruction::PutField(_)
            | Instruction::DefineField(_)
            | Instruction::DefineMethod { .. }
            | Instruction::DefineClass { .. }
            | Instruction::GetArg(_)
            | Instruction::PutArg(_)
            | Instruction::SetArg(_)
            | Instruction::GetLocal(_)
            | Instruction::PutLocal(_)
            | Instruction::SetLocal(_)
            | Instruction::SetLocalUninitialized(_)
            | Instruction::GetLocalCheck(_)
            | Instruction::InitializeLocal(_)
            | Instruction::InitializeDerivedLocal(_)
            | Instruction::PutLocalCheck(_)
            | Instruction::SetLocalCheck(_)
            | Instruction::CloseLocal(_)
            | Instruction::InitializePrivateName(_)
            | Instruction::InitializePrivateMethod(_)
            | Instruction::InitializePrivateAccessor(_)
            | Instruction::ReturnDerived(_)
            | Instruction::GetVarRef(_)
            | Instruction::GetVarRefCheck(_)
            | Instruction::PutVarRef(_)
            | Instruction::SetVarRef(_)
            | Instruction::PutVarRefCheck(_)
            | Instruction::InitializeVarRef(_)
            | Instruction::InitializeModuleImportCollision(_)
            | Instruction::GetVar(_)
            | Instruction::GetVarUndef(_)
            | Instruction::DeleteVar(_)
            | Instruction::PutVar(_)
            | Instruction::PutVarInit(_)
            | Instruction::GlobalReference(_)
            | Instruction::IfFalse(_)
            | Instruction::IfTrue(_)
            | Instruction::Goto(_)
            | Instruction::Catch(_)
            | Instruction::Gosub(_)
    )
}
