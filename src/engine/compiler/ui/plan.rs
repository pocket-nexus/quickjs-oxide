//! Explicit, single-use UI compiler plans (`ViewPlan`, `TxPlan`) and their internal
//! self-consistency verifiers (`docs/perceus-ui/implementation.md#212-plans-and-plan-verification`).
//!
//! Guardrails:
//! - Plans are built once and consumed once; no optimization passes run on them.
//! - Plans model only Perceus-UI semantics (nodes, bindings, regions, slots, handlers, draft write sites),
//!   never general JavaScript statements, expressions, or control flow.
//! - Unmount / cleanup actions are derived structurally from `ViewUnitPlan` so mount/unmount
//!   symmetry holds by construction.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::engine::compiler::model::ir::FunctionId;
use crate::engine::compiler::ui::dirty::{DirtyAllocation, DirtyMask};
use crate::engine::compiler::ui::model::DomainId;
use crate::engine::compiler::ui::module_graph::ModuleId;
use crate::engine::compiler::ui::report::ComponentSlotReport;
use crate::engine::compiler::ui::summary::{ModelPath, ProgramSummaries, paths_related};

// ============================================================================
// ViewPlan: Tree of View Units & Structural Unmount Derivation
// ============================================================================

/// Static slot counts allocated on one `ViewUnit`'s instance record (`Implementation §4`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnitSlotCounts {
    pub nodes: usize,
    pub nums: usize,
    pub vals: usize,
    pub cap_nums: usize,
    pub cap_strs: usize,
    pub loc_nums: usize,
    pub loc_strs: usize,
}

/// Parent container handle for a planned host node, region, or child component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannedParent {
    /// Inherited parent handle argument (`Arg(mount_parent_arg)`).
    UnitArg,
    /// Host node slot created earlier in the same unit.
    NodeSlot(usize),
    /// Global overlay root (`<Portal>`).
    OverlayRoot,
}

/// Insertion anchor handle within a parent container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannedAnchor {
    /// Append at end of parent (`0`).
    Zero,
    /// Inherited anchor handle argument (`Arg(mount_anchor_arg)`).
    UnitArg,
    /// Insert before sibling host node slot.
    NodeSlot(usize),
    /// Insert before sibling dynamic region's first mounted node (`-regionId`).
    NegRegionSlot(usize),
    /// Sentinel used only by verifier negative tests to represent a missing anchor.
    Missing,
}

/// One host node created in a unit's `mount` function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedNode {
    pub slot: usize,
    pub host_type: i32,
    pub parent: PlannedParent,
    pub anchor: PlannedAnchor,
    /// True when mounted directly into `OverlayRoot` via `<Portal>` (must always destroy on unmount).
    pub is_portal_root: bool,
    pub static_style_id: Option<i32>,
}

/// One top-level root handle returned/managed by a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum PlannedRoot {
    NodeSlot {
        slot: usize,
        destroy_on_unmount: bool,
    },
    RegionSlot(usize),
    ChildHandleSlot(usize),
}

/// Category of a dynamic view binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannedBindingKind {
    DynamicClass,
    StyleProp(i32),
    StyleObject,
    Text,
    ImageSrc,
}

/// One dynamic attribute/text/style binding inside a unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedBinding {
    pub node_slot: usize,
    pub kind: PlannedBindingKind,
    /// Compiled `FunctionIr::ops` range of the expression when single-range; `None` for composite forms.
    pub expr_ops: Option<Range<usize>>,
    pub read_paths_d0: BTreeSet<ModelPath>,
    pub dirty_mask: DirtyMask,
    pub num_slots: Vec<usize>,
    pub val_slots: Vec<usize>,
}

/// One hoisted event handler group attached to a host node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedHandler {
    pub node_slot: usize,
    pub group_id: i32,
    pub event_mask: i32,
    pub cap_num_slots: Vec<usize>,
    pub cap_str_slots: Vec<usize>,
}

/// Dynamic control-flow region kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannedRegionKind {
    MultiReturn,
    Show,
    InlineCond,
    InlineMultiBranch,
    Defer,
    Switch,
    For,
    Index,
}

impl PlannedRegionKind {
    #[must_use]
    pub const fn is_list(self) -> bool {
        matches!(self, Self::For | Self::Index)
    }
}

/// One dynamic region (`Show`, `Switch`, `For`, `Index`, `Defer`, inline conditional/multi-return).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedRegion {
    pub kind: PlannedRegionKind,
    pub region_num_slot: usize,
    pub parent: PlannedParent,
    pub anchor: PlannedAnchor,
    /// Child unit IDs owned by this region (branch units for branch regions; single row unit for lists).
    pub child_unit_ids: Vec<Option<usize>>,
}

/// One mounted child component (or `<For>` empty fallback unit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedChildUnit {
    pub inst_num_slot: usize,
    pub root_node_slot: Option<usize>,
    pub child_unit_id: usize,
    pub always_destroy_host: bool,
    pub parent: PlannedParent,
    pub anchor: PlannedAnchor,
}

/// One imperative host registration that must be unregistered on unmount.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PlannedRegistration {
    TextInput { node_slot: usize },
    Scroll { node_slot: usize },
    FocusScope { scope_num_slot: usize },
}

/// Canonical cleanup item used to verify mount/unmount lifecycle symmetry 1-to-1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PlannedCleanup {
    ChildUnit {
        inst_num_slot: usize,
        always_destroy_host: bool,
    },
    BranchRegion {
        region_num_slot: usize,
        branch_count: usize,
    },
    ListRegion {
        region_num_slot: usize,
    },
    FreeRegion {
        region_num_slot: usize,
    },
    DestroyNode {
        node_slot: usize,
        always: bool,
    },
    TextInputNode {
        node_slot: usize,
    },
    ScrollNode {
        node_slot: usize,
    },
    PopFocusScope {
        scope_num_slot: usize,
    },
}

/// Complete single-use plan for one view unit (component root, branch, or list row).
#[derive(Clone, Debug)]
pub struct ViewUnitPlan {
    pub unit_id: usize,
    pub label: String,
    /// True for named component units surfaced in `UiBuildReport::components`.
    pub is_component: bool,
    pub comp_type_id: i32,
    pub ctx_arg_count: u16,
    pub slot_counts: UnitSlotCounts,
    pub nodes: Vec<PlannedNode>,
    pub roots: Vec<PlannedRoot>,
    pub frag_region_num_slot: Option<usize>,
    pub bindings: Vec<PlannedBinding>,
    pub handlers: Vec<PlannedHandler>,
    pub regions: Vec<PlannedRegion>,
    pub child_units: Vec<PlannedChildUnit>,
    pub registrations: Vec<PlannedRegistration>,
    pub direct_read_paths_d0: BTreeSet<ModelPath>,
    pub subtree_mask: DirtyMask,
    pub has_override_subtree_mask: bool,
    /// Cleanup list emitted for this unit (derived directly from [`Self::derive_expected_cleanups`]
    /// during code generation, and checked by [`verify_view_plan`] for 1-to-1 lifecycle symmetry).
    pub emitted_cleanups: Vec<PlannedCleanup>,
}

impl ViewUnitPlan {
    /// Derive the exact unmount cleanup sequence in LIFO teardown order solely from this unit's
    /// planned dynamic regions, child units, fragment region, registrations, portal roots, and roots.
    #[must_use]
    pub fn derive_expected_cleanups(&self) -> Vec<PlannedCleanup> {
        let mut expected = Vec::new();

        // 1. Tear down nested dynamic regions and child component units first (LIFO)
        //    so inner focus scopes / inputs / subtrees unmount before outer containers.
        for region in self.regions.iter().rev() {
            if region.kind.is_list() {
                expected.push(PlannedCleanup::ListRegion {
                    region_num_slot: region.region_num_slot,
                });
            } else {
                expected.push(PlannedCleanup::BranchRegion {
                    region_num_slot: region.region_num_slot,
                    branch_count: region.child_unit_ids.len(),
                });
            }
        }

        for child in self.child_units.iter().rev() {
            expected.push(PlannedCleanup::ChildUnit {
                inst_num_slot: child.inst_num_slot,
                always_destroy_host: child.always_destroy_host,
            });
        }

        // 2. Free this unit's multi-root fragment region handle (if any).
        if let Some(frag_slot) = self.frag_region_num_slot {
            expected.push(PlannedCleanup::FreeRegion {
                region_num_slot: frag_slot,
            });
        }

        // 3. Unregister imperative host registrations before destroying host nodes.
        for reg in self.registrations.iter().rev() {
            match *reg {
                PlannedRegistration::TextInput { node_slot } => {
                    expected.push(PlannedCleanup::TextInputNode { node_slot });
                }
                PlannedRegistration::Scroll { node_slot } => {
                    expected.push(PlannedCleanup::ScrollNode { node_slot });
                }
                PlannedRegistration::FocusScope { scope_num_slot } => {
                    expected.push(PlannedCleanup::PopFocusScope { scope_num_slot });
                }
            }
        }

        // 4. Destroy `<Portal>` overlay root nodes unconditionally (`always = true`).
        for node in self.nodes.iter().rev() {
            if node.is_portal_root {
                expected.push(PlannedCleanup::DestroyNode {
                    node_slot: node.slot,
                    always: true,
                });
            }
        }

        // 5. Destroy this unit's own root host nodes when `destroyRoot !== 0`.
        for root in self.roots.iter().rev() {
            if let PlannedRoot::NodeSlot {
                slot,
                destroy_on_unmount: true,
            } = *root
            {
                expected.push(PlannedCleanup::DestroyNode {
                    node_slot: slot,
                    always: false,
                });
            }
        }

        expected
    }
}

/// Complete view plan for a compiled Perceus-UI application.
#[derive(Clone, Debug, Default)]
pub struct ViewPlan {
    pub units: Vec<ViewUnitPlan>,
    pub root_unit_id: Option<usize>,
}

impl ViewPlan {
    /// Derive `UiBuildReport::components` directly from the verified `ViewPlan` (`Implementation §2.12`).
    #[must_use]
    pub fn to_component_slot_reports(&self) -> Vec<ComponentSlotReport> {
        self.units
            .iter()
            .filter(|u| u.is_component)
            .map(|u| ComponentSlotReport {
                name: u.label.clone(),
                node_slots: u.slot_counts.nodes,
                num_slots: u.slot_counts.nums,
                cap_num_slots: u.slot_counts.cap_nums,
                cap_str_slots: u.slot_counts.cap_strs,
                loc_num_slots: u.slot_counts.loc_nums,
                loc_str_slots: u.slot_counts.loc_strs,
                val_slots: u.slot_counts.vals,
                subtree_dirty_words: u.subtree_mask.words.clone(),
            })
            .collect()
    }
}

/// Check whether `sub` is bitwise covered by `sup` (`(sub & !sup) == 0`).
#[must_use]
pub fn dirty_mask_covers(sup: &DirtyMask, sub: &DirtyMask) -> bool {
    for (i, &req_word) in sub.words.iter().enumerate() {
        let got_word = sup.words.get(i).copied().unwrap_or(0);
        if (req_word & !got_word) != 0 {
            return false;
        }
    }
    true
}

/// Verify all internal self-consistency invariants of a [`ViewPlan`]
/// (`Implementation §2.12`):
/// 1. Unit graph integrity (unique unit IDs, valid root & child unit references).
/// 2. Slot bounds and uniqueness across `NODES`, `NUMS`, `VALS`, `CAP_NUMS`, `CAP_STRS`.
/// 3. Region anchor & parent validity, plus multi-root fragment region presence.
/// 4. Mount/unmount lifecycle symmetry (`derive_expected_cleanups()` == `emitted_cleanups`).
/// 5. Binding dirty-mask coverage and unit subtree-mask composition.
pub fn verify_view_plan(plan: &ViewPlan, dirty: &DirtyAllocation) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let mut by_id: BTreeMap<usize, &ViewUnitPlan> = BTreeMap::new();

    for u in &plan.units {
        if by_id.insert(u.unit_id, u).is_some() {
            errors.push(format!(
                "ViewPlan: duplicate unit_id {} (label `{}`)",
                u.unit_id, u.label
            ));
        }
    }
    if let Some(rid) = plan.root_unit_id
        && !by_id.contains_key(&rid)
    {
        errors.push(format!(
            "ViewPlan: root_unit_id {rid} does not exist in units"
        ));
    }

    let d0 = dirty.domains.first();

    for u in &plan.units {
        let ctx = format!("unit {} (`{}`)", u.unit_id, u.label);

        // 1. Node slots: unique & within bounds
        let mut used_node_slots: BTreeSet<usize> = BTreeSet::new();
        let mut created_host_nodes: BTreeSet<usize> = BTreeSet::new();
        for node in &u.nodes {
            if node.slot >= u.slot_counts.nodes {
                errors.push(format!(
                    "{ctx}: node slot {} out of bounds (node_slots={})",
                    node.slot, u.slot_counts.nodes
                ));
            }
            if !used_node_slots.insert(node.slot) {
                errors.push(format!("{ctx}: duplicate node slot {}", node.slot));
            }
            if let PlannedParent::NodeSlot(ps) = node.parent {
                if ps == node.slot {
                    errors.push(format!("{ctx}: node slot {} is its own parent", node.slot));
                } else if !created_host_nodes.contains(&ps) {
                    errors.push(format!(
                        "{ctx}: node slot {} references undeclared parent node slot {ps}",
                        node.slot
                    ));
                }
            }
            if matches!(node.anchor, PlannedAnchor::Missing) {
                errors.push(format!("{ctx}: node slot {} has Missing anchor", node.slot));
            }
            created_host_nodes.insert(node.slot);
        }

        // 2. Structural num slots (regions, frag region, child units, focus scopes)
        let mut used_structural_num_slots: BTreeSet<usize> = BTreeSet::new();
        let mut check_num_slot = |slot: usize, role: &str, errs: &mut Vec<String>| {
            if slot >= u.slot_counts.nums {
                errs.push(format!(
                    "{ctx}: {role} num slot {slot} out of bounds (num_slots={})",
                    u.slot_counts.nums
                ));
            }
            if !used_structural_num_slots.insert(slot) {
                errs.push(format!("{ctx}: duplicate num slot {slot} ({role})"));
            }
        };

        if let Some(frag_slot) = u.frag_region_num_slot {
            check_num_slot(frag_slot, "fragment region", &mut errors);
        }
        if u.roots.len() > 1 && u.frag_region_num_slot.is_none() {
            errors.push(format!(
                "{ctx}: multi-root unit ({} roots) missing fragment region slot",
                u.roots.len()
            ));
        }

        for child in &u.child_units {
            check_num_slot(child.inst_num_slot, "child unit inst", &mut errors);
            if let Some(rns) = child.root_node_slot {
                if rns >= u.slot_counts.nodes {
                    errors.push(format!(
                        "{ctx}: child unit root node slot {rns} out of bounds (node_slots={})",
                        u.slot_counts.nodes
                    ));
                }
                if !used_node_slots.insert(rns) {
                    errors.push(format!(
                        "{ctx}: duplicate node slot {rns} (child unit root)"
                    ));
                }
            }
            if !by_id.contains_key(&child.child_unit_id) {
                errors.push(format!(
                    "{ctx}: child unit references unknown child_unit_id {}",
                    child.child_unit_id
                ));
            }
            if let PlannedParent::NodeSlot(ps) = child.parent
                && !created_host_nodes.contains(&ps)
            {
                errors.push(format!(
                    "{ctx}: child unit references undeclared parent node slot {ps}"
                ));
            }
            if matches!(child.anchor, PlannedAnchor::Missing) {
                errors.push(format!("{ctx}: child unit has Missing anchor"));
            }
        }

        for reg in &u.registrations {
            match *reg {
                PlannedRegistration::TextInput { node_slot }
                | PlannedRegistration::Scroll { node_slot } => {
                    if !created_host_nodes.contains(&node_slot) {
                        errors.push(format!(
                            "{ctx}: registration references undeclared node slot {node_slot}"
                        ));
                    }
                }
                PlannedRegistration::FocusScope { scope_num_slot } => {
                    check_num_slot(scope_num_slot, "focus scope", &mut errors);
                }
            }
        }

        // 3. Dynamic regions: anchor, parent, slot uniqueness, child unit existence
        for region in &u.regions {
            check_num_slot(region.region_num_slot, "region", &mut errors);
            if let PlannedParent::NodeSlot(ps) = region.parent
                && !created_host_nodes.contains(&ps)
            {
                errors.push(format!(
                    "{ctx}: region {:?} (slot {}) references undeclared parent node slot {ps}",
                    region.kind, region.region_num_slot
                ));
            }
            match region.anchor {
                PlannedAnchor::Missing => {
                    errors.push(format!(
                        "{ctx}: region {:?} (slot {}) is missing an insertion anchor",
                        region.kind, region.region_num_slot
                    ));
                }
                PlannedAnchor::NodeSlot(ans) if ans >= u.slot_counts.nodes => {
                    errors.push(format!(
                        "{ctx}: region {:?} anchor node slot {ans} out of bounds (node_slots={})",
                        region.kind, u.slot_counts.nodes
                    ));
                }
                PlannedAnchor::NegRegionSlot(ars) if ars >= u.slot_counts.nums => {
                    errors.push(format!(
                        "{ctx}: region {:?} anchor region slot {ars} out of bounds (num_slots={})",
                        region.kind, u.slot_counts.nums
                    ));
                }
                _ => {}
            }
            for child_uid in region.child_unit_ids.iter().flatten() {
                if !by_id.contains_key(child_uid) {
                    errors.push(format!(
                        "{ctx}: region {:?} references unknown child_unit_id {child_uid}",
                        region.kind
                    ));
                }
            }
        }

        // 4. Roots refer to valid slots in this unit
        for root in &u.roots {
            match *root {
                PlannedRoot::NodeSlot { slot, .. } => {
                    if !created_host_nodes.contains(&slot) {
                        errors.push(format!(
                            "{ctx}: root NodeSlot({slot}) not created in this unit"
                        ));
                    }
                }
                PlannedRoot::ChildHandleSlot(slot) => {
                    if !used_node_slots.contains(&slot) {
                        errors.push(format!(
                            "{ctx}: root ChildHandleSlot({slot}) not allocated in this unit"
                        ));
                    }
                }
                PlannedRoot::RegionSlot(rs) => {
                    if !used_structural_num_slots.contains(&rs) {
                        errors.push(format!(
                            "{ctx}: root RegionSlot({rs}) not allocated in this unit"
                        ));
                    }
                }
            }
        }

        // 5. Bindings: slot bounds, no collision with structural slots, dirty mask covers read set
        let mut used_binding_num_slots: BTreeSet<usize> = BTreeSet::new();
        for (bi, binding) in u.bindings.iter().enumerate() {
            if !created_host_nodes.contains(&binding.node_slot) {
                errors.push(format!(
                    "{ctx}: binding #{bi} ({:?}) targets undeclared node slot {}",
                    binding.kind, binding.node_slot
                ));
            }
            for &ns in &binding.num_slots {
                if ns >= u.slot_counts.nums {
                    errors.push(format!(
                        "{ctx}: binding #{bi} num slot {ns} out of bounds (num_slots={})",
                        u.slot_counts.nums
                    ));
                }
                if used_structural_num_slots.contains(&ns) || !used_binding_num_slots.insert(ns) {
                    errors.push(format!(
                        "{ctx}: binding #{bi} num slot {ns} collides with another slot"
                    ));
                }
            }
            for &vs in &binding.val_slots {
                if vs >= u.slot_counts.vals {
                    errors.push(format!(
                        "{ctx}: binding #{bi} val slot {vs} out of bounds (val_slots={})",
                        u.slot_counts.vals
                    ));
                }
            }
            if let Some(d0) = d0 {
                let req = d0.read_mask_for(&binding.read_paths_d0);
                if !dirty_mask_covers(&binding.dirty_mask, &req) {
                    errors.push(format!(
                        "{ctx}: binding #{bi} ({:?}) dirty_mask does not cover its read_paths_d0",
                        binding.kind
                    ));
                }
            }
            if !dirty_mask_covers(&u.subtree_mask, &binding.dirty_mask) {
                errors.push(format!(
                    "{ctx}: subtree_mask does not cover binding #{bi} ({:?}) dirty_mask",
                    binding.kind
                ));
            }
        }

        // 6. Handlers: node slot & capture slot bounds
        for (hi, h) in u.handlers.iter().enumerate() {
            if !created_host_nodes.contains(&h.node_slot) {
                errors.push(format!(
                    "{ctx}: handler #{hi} targets undeclared node slot {}",
                    h.node_slot
                ));
            }
            for &cns in &h.cap_num_slots {
                if cns >= u.slot_counts.cap_nums {
                    errors.push(format!(
                        "{ctx}: handler #{hi} cap_num slot {cns} out of bounds (cap_num_slots={})",
                        u.slot_counts.cap_nums
                    ));
                }
            }
            for &css in &h.cap_str_slots {
                if css >= u.slot_counts.cap_strs {
                    errors.push(format!(
                        "{ctx}: handler #{hi} cap_str slot {css} out of bounds (cap_str_slots={})",
                        u.slot_counts.cap_strs
                    ));
                }
            }
        }

        // 7. Subtree dirty mask covers direct reads and all child units
        if let Some(d0) = d0 {
            let direct_req = d0.read_mask_for(&u.direct_read_paths_d0);
            if !dirty_mask_covers(&u.subtree_mask, &direct_req) {
                errors.push(format!(
                    "{ctx}: subtree_mask does not cover unit's own direct_read_paths_d0"
                ));
            }
            let mut expected_union = direct_req;
            for region in &u.regions {
                for &cid_opt in &region.child_unit_ids {
                    if let Some(cid) = cid_opt
                        && let Some(child_u) = by_id.get(&cid)
                    {
                        let child_direct = d0.read_mask_for(&child_u.direct_read_paths_d0);
                        expected_union.union_with(&child_direct);
                        if !child_u.has_override_subtree_mask {
                            expected_union.union_with(&child_u.subtree_mask);
                        }
                    }
                }
            }
            for child in &u.child_units {
                if let Some(child_u) = by_id.get(&child.child_unit_id) {
                    let child_direct = d0.read_mask_for(&child_u.direct_read_paths_d0);
                    expected_union.union_with(&child_direct);
                    if !child_u.has_override_subtree_mask {
                        expected_union.union_with(&child_u.subtree_mask);
                    }
                }
            }
            if !dirty_mask_covers(&u.subtree_mask, &expected_union) {
                errors.push(format!(
                    "{ctx}: subtree_mask does not cover union of bindings and child units"
                ));
            }
        }

        // 8. Lifecycle symmetry: derived expected cleanups === emitted cleanups (multiset equality)
        let mut expected = u.derive_expected_cleanups();
        let mut emitted = u.emitted_cleanups.clone();
        expected.sort();
        emitted.sort();
        if expected != emitted {
            errors.push(format!(
                "{ctx}: unmount lifecycle symmetry mismatch: expected {:?}, emitted {:?}",
                expected, emitted
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// ============================================================================
// TxPlan: Draft Write-Site Table, Derived Write Sets & Soundness Verifier
// ============================================================================

/// Kind of draft mutation recorded in [`TxPlan::write_sites`] (`Implementation §2.12`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxWriteKind {
    /// Direct top-level field write `d.k = v` / `d.k += v` / `d.k++`.
    FieldWrite { field: String },
    /// Nested field write `d.a.b = v`.
    NestedFieldWrite { chain: Vec<String> },
    /// Array length write `d.items.length = 0`.
    ArrayLengthWrite { arr_chain: Vec<String> },
    /// Array element or element-field write `d.items[i] = v` / `d.items[i].f = v`.
    ArrayIndexWrite {
        arr_chain: Vec<String>,
        elem_field: Option<String>,
    },
    /// Mutating array method call (`push`, `pop`, `removeAt`, `swap`, etc.).
    ArrayMethod {
        arr_chain: Vec<String>,
        method: String,
    },
    /// Synchronous sub-transaction call `subTx(d.sub, ...)` or `subTx(d.items[i], ...)`.
    SubTxCall {
        sub_tx_id: usize,
        prefix: Vec<String>,
        is_array_elem: bool,
    },
    /// Framework `perceus-ui/nav` mutation (`push`, `pop`, `replace`, `resetTo`).
    NavHelperCall {
        nav_chain: Vec<String>,
        method: String,
    },
    /// Mutating helper call (or helper with `may_write_unknown`).
    HelperCall {
        helper_id: usize,
        helper_name: String,
        may_write_unknown: bool,
    },
    /// Indirect/unknown call receiving a `ModelSlice` (conservative whole-slice dirtying).
    UnknownCallWrite,
    /// Numeric workspace `buffer` write (`via_helper == true` when mutated inside a callee helper).
    BufferWrite { buffer_id: u16, via_helper: bool },
}

impl TxWriteKind {
    /// Whether this write site is expected to be rewritten directly in `tx.rs`'s
    /// transaction body rewriter (vs handled inside a callee helper).
    #[must_use]
    pub fn expects_direct_tx_rewrite(&self) -> bool {
        matches!(
            self,
            Self::FieldWrite { .. }
                | Self::NestedFieldWrite { .. }
                | Self::ArrayLengthWrite { .. }
                | Self::ArrayIndexWrite { .. }
                | Self::ArrayMethod { .. }
                | Self::SubTxCall { .. }
                | Self::NavHelperCall { .. }
                | Self::BufferWrite {
                    via_helper: false,
                    ..
                }
        )
    }
}

/// One draft mutation site discovered by `summary.rs` during symbolic execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxWriteSite {
    /// Terminating instruction index (`PutField`, `PutArrayEl`, `Call`, `CallMethod`) in the
    /// original pre-splice `FunctionIr::ops`.
    pub op_idx: usize,
    /// Source byte offset of the terminating instruction (for shadow matching against `tx.rs`).
    pub pc_off: usize,
    /// Parser-marked `FunctionIr::ops` range (`UiExprRange::op_start..op_end`) when available.
    pub op_range: Option<Range<usize>>,
    /// Resolved paths dirtied in this transaction's mask domain.
    pub paths: Vec<ModelPath>,
    /// Resolved element-domain writes `(DomainId, ModelPath)` dirtied by this site.
    pub elem_domain_writes: Vec<(DomainId, ModelPath)>,
    pub kind: TxWriteKind,
    pub in_branch: bool,
}

/// Execution mode decided during planning (`Implementation §2.5`, `§2.12`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxExecutionMode {
    InPlace,
    CopyFallback { reasons: Vec<String> },
}

/// Unclassified draft use that forces `CopyFallback` rather than silent omission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnclassifiedDraftUse {
    pub op_idx: Option<usize>,
    pub reason: String,
}

/// Single-use transaction plan (`Implementation §2.12`): write-site table + execution mode.
/// Write sets and dirty masks are derived strictly from `write_sites`.
#[derive(Clone, Debug)]
pub struct TxPlan {
    pub tx_id: usize,
    pub name: String,
    pub module_id: ModuleId,
    pub body_fn_id: FunctionId,
    pub domain_id: DomainId,
    pub write_sites: Vec<TxWriteSite>,
    pub unclassified_uses: Vec<UnclassifiedDraftUse>,
    pub execution_mode: TxExecutionMode,
}

impl TxPlan {
    /// Derive `(unconditional_writes, conditional_writes, element_domain_writes)` strictly
    /// from [`Self::write_sites`] (`Implementation §2.12`).
    #[must_use]
    pub fn derive_write_sets(
        &self,
    ) -> (
        BTreeSet<ModelPath>,
        BTreeSet<ModelPath>,
        Vec<(DomainId, ModelPath)>,
    ) {
        let mut uncond = BTreeSet::new();
        let mut cond = BTreeSet::new();
        let mut elem = Vec::new();
        for site in &self.write_sites {
            for mp in &site.paths {
                if site.in_branch {
                    cond.insert(mp.clone());
                } else {
                    uncond.insert(mp.clone());
                }
            }
            for pair in &site.elem_domain_writes {
                if !elem.contains(pair) {
                    elem.push(pair.clone());
                }
            }
        }
        // Conservative whole-domain fallback when no concrete write sites were observed
        // (e.g. a no-op or unrecognized mutation path).
        if uncond.is_empty() && cond.is_empty() {
            cond.insert(ModelPath::Field(Vec::new()));
        }
        (uncond, cond, elem)
    }
}

/// Completeness audit record comparing `TxPlan::write_sites` against the sites emitted by
/// `emit_authored_tx_from_plan`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxPlanEmissionAudit {
    pub tx_id: usize,
    pub tx_name: String,
    /// Number of direct write sites in `TxPlan` emitted by `emit_authored_tx_from_plan`.
    pub matched_count: usize,
    /// Write sites in `TxPlan` (direct body mutations) NOT emitted by `emit_authored_tx_from_plan`.
    pub plan_only: Vec<(usize, String)>,
    /// Rewrites performed during emission whose original op index had NO matching `TxPlan` write site.
    pub emitted_only: Vec<(usize, String)>,
}

/// Verify all internal self-consistency invariants of [`TxPlan`]s (`Implementation §2.12`):
/// 1. Write sets in `summaries.txs` match `plan.derive_write_sets()` (single source of truth).
/// 2. Section 3.2 dirty-bit soundness: every write site's path is covered by `tx_all_masks`
///    (and `tx_unconditional_masks` when `!in_branch`) against every related `ReaderSite`.
/// 3. Exhaustive draft classification: any unclassified draft use forces `CopyFallback`.
/// 4. Conservative helper fallback: every `HelperCall { may_write_unknown: true }` dirties
///    at least one path.
/// 5. Parser range bounds: any attached `op_range` covers `op_idx`.
pub fn verify_tx_plans(
    plans: &[TxPlan],
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    if plans.len() != summaries.txs.len() {
        errors.push(format!(
            "TxPlan count ({}) != TxWriteSummary count ({})",
            plans.len(),
            summaries.txs.len()
        ));
    }

    for plan in plans {
        let ctx = format!("tx #{} (`{}`)", plan.tx_id, plan.name);

        // 1. Exhaustive draft classification
        if !plan.unclassified_uses.is_empty()
            && !matches!(plan.execution_mode, TxExecutionMode::CopyFallback { .. })
        {
            errors.push(format!(
                "{ctx}: has {} unclassified draft use(s) but execution_mode is InPlace",
                plan.unclassified_uses.len()
            ));
        }

        // 2. Write-set single source of truth
        if let Some(tx_sum) = summaries.txs.get(plan.tx_id) {
            let (exp_u, exp_c, exp_e) = plan.derive_write_sets();
            if tx_sum.unconditional_writes != exp_u
                || tx_sum.conditional_writes != exp_c
                || tx_sum.element_domain_writes != exp_e
            {
                errors.push(format!(
                    "{ctx}: TxWriteSummary diverged from TxPlan::derive_write_sets()"
                ));
            }
        }

        let dom_plan = dirty.domains.get(plan.domain_id);
        let tx_all_mask = dirty.tx_all_masks.get(plan.tx_id);
        let tx_uncond_mask = dirty.tx_unconditional_masks.get(plan.tx_id);
        let tx_elem_masks = dirty.tx_elem_domain_masks.get(plan.tx_id);

        for (si, site) in plan.write_sites.iter().enumerate() {
            // 3. Parser range covers op_idx
            if let Some(r) = &site.op_range
                && !(r.start <= site.op_idx && site.op_idx < r.end)
            {
                errors.push(format!(
                    "{ctx}: write site #{si} ({:?}) op_idx {} outside parser op_range {:?}",
                    site.kind, site.op_idx, r
                ));
            }

            // 4. `may_write_unknown` helper must conservatively dirty at least one path
            if let TxWriteKind::HelperCall {
                helper_name,
                may_write_unknown: true,
                ..
            } = &site.kind
                && site.paths.is_empty()
                && site.elem_domain_writes.is_empty()
            {
                errors.push(format!(
                    "{ctx}: write site #{si} calls may_write_unknown helper `{helper_name}` without dirtying any path"
                ));
            }

            // 5. Section 3.2 correctness condition against every ReaderSite in the same domain
            if let (Some(dp), Some(all_m)) = (dom_plan, tx_all_mask) {
                for wp in &site.paths {
                    for reader in &summaries.readers {
                        if reader.domain_id != plan.domain_id {
                            continue;
                        }
                        for rp in &reader.paths {
                            if paths_related(wp, rp) {
                                let r_mask = dp.read_mask_for([rp]);
                                if !r_mask.is_zero() && !all_m.intersects(&r_mask) {
                                    errors.push(format!(
                                        "{ctx}: Section 3.2 violation: write site #{si} path `{}` related to reader `{}` path `{}` is NOT covered by tx_all_mask",
                                        wp.display_name(),
                                        reader.label,
                                        rp.display_name()
                                    ));
                                }
                                if !site.in_branch
                                    && let Some(uncond_m) = tx_uncond_mask
                                    && !r_mask.is_zero()
                                    && !uncond_m.intersects(&r_mask)
                                {
                                    errors.push(format!(
                                        "{ctx}: Section 3.2 violation: unconditional write site #{si} path `{}` related to reader `{}` path `{}` is NOT covered by tx_unconditional_mask",
                                        wp.display_name(),
                                        reader.label,
                                        rp.display_name()
                                    ));
                                }
                            }
                        }
                    }
                }
            }

            // 6. Element-domain Section 3.2 soundness check
            for (edom, ewp) in &site.elem_domain_writes {
                if let Some(edp) = dirty.domains.get(*edom) {
                    let elem_mask_for_dom = tx_elem_masks
                        .and_then(|list| list.iter().find(|(d, _)| d == edom).map(|(_, m)| m));
                    for reader in &summaries.readers {
                        if reader.domain_id != *edom {
                            continue;
                        }
                        for rp in &reader.paths {
                            if paths_related(ewp, rp) {
                                let r_mask = edp.read_mask_for([rp]);
                                if !r_mask.is_zero()
                                    && !elem_mask_for_dom.is_some_and(|em| em.intersects(&r_mask))
                                {
                                    errors.push(format!(
                                        "{ctx}: Section 3.2 element-domain {edom} violation: write site #{si} path `{}` related to reader `{}` path `{}` is NOT covered by tx_elem_domain_mask",
                                        ewp.display_name(),
                                        reader.label,
                                        rp.display_name()
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_dirty() -> DirtyAllocation {
        DirtyAllocation {
            domains: Vec::new(),
            merged_classes: Vec::new(),
            tx_unconditional_masks: Vec::new(),
            tx_all_masks: Vec::new(),
            tx_elem_domain_masks: Vec::new(),
            component_root_subtree_masks: Vec::new(),
            subscription_mask: DirtyMask::zero(1),
        }
    }

    fn base_multi_root_show_unit() -> ViewUnitPlan {
        ViewUnitPlan {
            unit_id: 2,
            label: "show_then".to_owned(),
            is_component: false,
            comp_type_id: 102,
            ctx_arg_count: 0,
            slot_counts: UnitSlotCounts {
                nodes: 2,
                nums: 1,
                ..UnitSlotCounts::default()
            },
            nodes: vec![
                PlannedNode {
                    slot: 0,
                    host_type: 0,
                    parent: PlannedParent::UnitArg,
                    anchor: PlannedAnchor::UnitArg,
                    is_portal_root: false,
                    static_style_id: Some(1),
                },
                PlannedNode {
                    slot: 1,
                    host_type: 1,
                    parent: PlannedParent::UnitArg,
                    anchor: PlannedAnchor::UnitArg,
                    is_portal_root: false,
                    static_style_id: Some(2),
                },
            ],
            roots: vec![
                PlannedRoot::NodeSlot {
                    slot: 0,
                    destroy_on_unmount: true,
                },
                PlannedRoot::NodeSlot {
                    slot: 1,
                    destroy_on_unmount: true,
                },
            ],
            frag_region_num_slot: Some(0),
            bindings: Vec::new(),
            handlers: Vec::new(),
            regions: Vec::new(),
            child_units: Vec::new(),
            registrations: Vec::new(),
            direct_read_paths_d0: BTreeSet::new(),
            subtree_mask: DirtyMask::zero(1),
            has_override_subtree_mask: false,
            emitted_cleanups: vec![
                PlannedCleanup::FreeRegion { region_num_slot: 0 },
                PlannedCleanup::DestroyNode {
                    node_slot: 0,
                    always: false,
                },
                PlannedCleanup::DestroyNode {
                    node_slot: 1,
                    always: false,
                },
            ],
        }
    }

    #[test]
    fn verifier_catches_multi_root_show_unmount_residue() {
        let dirty = empty_dirty();
        // Valid multi-root `<Show>` branch passes:
        let ok_plan = ViewPlan {
            units: vec![base_multi_root_show_unit()],
            root_unit_id: Some(2),
        };
        assert!(verify_view_plan(&ok_plan, &dirty).is_ok());

        // Dropping destroy cleanup for root #2 (classic multi-root `<Show>` residue bug) MUST fail!
        let mut buggy = base_multi_root_show_unit();
        buggy.emitted_cleanups.retain(|c| {
            !matches!(
                c,
                PlannedCleanup::DestroyNode {
                    node_slot: 1,
                    always: false
                }
            )
        });
        let err = verify_view_plan(
            &ViewPlan {
                units: vec![buggy],
                root_unit_id: Some(2),
            },
            &dirty,
        )
        .expect_err("Verifier must catch missing root destroy in multi-root <Show>");
        assert!(
            err.iter().any(|m| m.contains("unmount lifecycle symmetry")),
            "unexpected verifier errors: {err:?}"
        );
    }

    #[test]
    fn verifier_catches_missing_region_anchor_and_slot_collisions() {
        let dirty = empty_dirty();
        let mut unit = base_multi_root_show_unit();
        unit.slot_counts.nums = 2;
        unit.regions.push(PlannedRegion {
            kind: PlannedRegionKind::Show,
            region_num_slot: 0, // collides with frag_region_num_slot = 0!
            parent: PlannedParent::UnitArg,
            anchor: PlannedAnchor::Missing,
            child_unit_ids: vec![],
        });
        let errs = verify_view_plan(
            &ViewPlan {
                units: vec![unit],
                root_unit_id: Some(2),
            },
            &dirty,
        )
        .expect_err("Verifier must catch missing anchor and colliding region slot");
        assert!(errs.iter().any(|m| m.contains("duplicate num slot 0")));
        assert!(
            errs.iter()
                .any(|m| m.contains("missing an insertion anchor"))
        );
    }

    #[test]
    fn verifier_catches_uncovered_binding_dirty_mask() {
        use crate::engine::compiler::ui::dirty::{DirtyEquivalenceClass, DomainDirtyPlan};
        let path_a = ModelPath::Field(vec!["count".to_owned()]);
        let mut read_a = BTreeSet::new();
        read_a.insert(path_a.clone());
        let d0 = DomainDirtyPlan {
            domain_id: 0,
            domain_name: "root".to_owned(),
            classes: vec![DirtyEquivalenceClass {
                bit_index: 0,
                paths: vec![path_a.clone()],
                reader_count: 1,
            }],
            path_to_bit: BTreeMap::from([(path_a, 0)]),
            word_count: 1,
        };
        let dirty = DirtyAllocation {
            domains: vec![d0],
            merged_classes: Vec::new(),
            tx_unconditional_masks: Vec::new(),
            tx_all_masks: Vec::new(),
            tx_elem_domain_masks: Vec::new(),
            component_root_subtree_masks: Vec::new(),
            subscription_mask: DirtyMask::zero(1),
        };

        let mut unit = base_multi_root_show_unit();
        unit.slot_counts.nums = 2;
        unit.bindings.push(PlannedBinding {
            node_slot: 1,
            kind: PlannedBindingKind::Text,
            expr_ops: None,
            read_paths_d0: read_a,
            dirty_mask: DirtyMask::zero(1), // BUG: does not cover bit 0!
            num_slots: vec![1],
            val_slots: vec![],
        });
        let errs = verify_view_plan(
            &ViewPlan {
                units: vec![unit],
                root_unit_id: Some(2),
            },
            &dirty,
        )
        .expect_err("Verifier must catch uncovered binding dirty mask");
        assert!(
            errs.iter()
                .any(|m| m.contains("does not cover its read_paths_d0"))
        );
    }

    #[test]
    fn tx_plan_verifier_catches_section_3_2_violation_and_unclassified_draft_use() {
        use crate::engine::compiler::ui::dirty::{DirtyEquivalenceClass, DomainDirtyPlan};
        use crate::engine::compiler::ui::summary::{ReaderSite, TxWriteSummary};

        let path_count = ModelPath::Field(vec!["count".to_owned()]);
        let d0 = DomainDirtyPlan {
            domain_id: 0,
            domain_name: "root".to_owned(),
            classes: vec![DirtyEquivalenceClass {
                bit_index: 0,
                paths: vec![path_count.clone()],
                reader_count: 1,
            }],
            path_to_bit: BTreeMap::from([(path_count.clone(), 0)]),
            word_count: 1,
        };
        let dirty = DirtyAllocation {
            domains: vec![d0],
            merged_classes: Vec::new(),
            tx_unconditional_masks: vec![DirtyMask::zero(1)], // BUG: misses bit 0!
            tx_all_masks: vec![DirtyMask::zero(1)],           // BUG: misses bit 0!
            tx_elem_domain_masks: vec![Vec::new()],
            component_root_subtree_masks: Vec::new(),
            subscription_mask: DirtyMask::zero(1),
        };
        let plan = TxPlan {
            tx_id: 0,
            name: "inc".to_owned(),
            module_id: 0,
            body_fn_id: 1,
            domain_id: 0,
            write_sites: vec![TxWriteSite {
                op_idx: 3,
                pc_off: 10,
                op_range: Some(0..4),
                paths: vec![path_count.clone()],
                elem_domain_writes: Vec::new(),
                kind: TxWriteKind::FieldWrite {
                    field: "count".to_owned(),
                },
                in_branch: false,
            }],
            unclassified_uses: vec![UnclassifiedDraftUse {
                op_idx: Some(5),
                reason: "escaped draft".to_owned(),
            }],
            execution_mode: TxExecutionMode::InPlace, // BUG: must be CopyFallback!
        };
        let (u, c, e) = plan.derive_write_sets();
        let summaries = ProgramSummaries {
            helpers: Vec::new(),
            txs: vec![TxWriteSummary {
                tx_id: 0,
                domain_id: 0,
                slice_type: None,
                unconditional_writes: u,
                conditional_writes: c,
                element_domain_writes: e,
                reads: BTreeSet::new(),
                has_uncovered_calls: false,
            }],
            components: Vec::new(),
            readers: vec![ReaderSite {
                id: 0,
                domain_id: 0,
                owner_component: Some(0),
                label: "Text".to_owned(),
                paths: BTreeSet::from([path_count]),
            }],
            subscription_reader_id: None,
            required_capabilities: BTreeSet::new(),
            copying_array_ops: Vec::new(),
            share_pack_crossings: Vec::new(),
            ordinary_calls: Vec::new(),
            tx_plans: vec![plan.clone()],
            tx_called_helpers: BTreeSet::new(),
        };

        let errs = verify_tx_plans(&[plan], &summaries, &dirty)
            .expect_err("Verifier must catch Section 3.2 miss and unclassified draft use");
        assert!(errs.iter().any(|m| m.contains("Section 3.2 violation")));
        assert!(errs.iter().any(|m| m.contains("unclassified draft use")));
    }

    #[test]
    fn tx_plan_verifier_catches_unknown_helper_without_dirty_paths() {
        use crate::engine::compiler::ui::summary::TxWriteSummary;

        let dirty = empty_dirty();
        let plan = TxPlan {
            tx_id: 0,
            name: "badHelper".to_owned(),
            module_id: 0,
            body_fn_id: 1,
            domain_id: 0,
            write_sites: vec![TxWriteSite {
                op_idx: 2,
                pc_off: 8,
                op_range: Some(0..3),
                paths: Vec::new(), // BUG: may_write_unknown must dirty passed slice!
                elem_domain_writes: Vec::new(),
                kind: TxWriteKind::HelperCall {
                    helper_id: 0,
                    helper_name: "opaqueHelper".to_owned(),
                    may_write_unknown: true,
                },
                in_branch: true,
            }],
            unclassified_uses: Vec::new(),
            execution_mode: TxExecutionMode::InPlace,
        };
        let (u, c, e) = plan.derive_write_sets();
        let summaries = ProgramSummaries {
            helpers: Vec::new(),
            txs: vec![TxWriteSummary {
                tx_id: 0,
                domain_id: 0,
                slice_type: None,
                unconditional_writes: u,
                conditional_writes: c,
                element_domain_writes: e,
                reads: BTreeSet::new(),
                has_uncovered_calls: true,
            }],
            components: Vec::new(),
            readers: Vec::new(),
            subscription_reader_id: None,
            required_capabilities: BTreeSet::new(),
            copying_array_ops: Vec::new(),
            share_pack_crossings: Vec::new(),
            ordinary_calls: Vec::new(),
            tx_plans: vec![plan.clone()],
            tx_called_helpers: BTreeSet::new(),
        };

        let errs = verify_tx_plans(&[plan], &summaries, &dirty)
            .expect_err("Verifier must catch may_write_unknown helper with empty paths");
        assert!(errs.iter().any(|m| m.contains("may_write_unknown")));
    }

    #[test]
    fn compiled_multi_root_show_view_plan_catches_simulated_residue() {
        use crate::engine::compiler::ui::view::HostEncoding;
        use crate::engine::compiler::ui::{
            DEFAULT_DIRTY_BIT_BUDGET, PipelineConfig, run_full_pipeline,
        };
        use std::path::PathBuf;

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let packages_root = manifest_dir.join("packages");
        let entry = PathBuf::from("/virtual/multi_root_show.tsx");
        let src = r#"
import { defineApp, tx, View, Text, Show } from "perceus-ui";
import type { Draft, Focus } from "perceus-ui";

interface Model {
  open: boolean;
  count: number;
}

const toggle = tx((d: Draft<Model>) => {
  d.open = !d.open;
  d.count = d.count + 1;
});

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col">
      <Show when={m.open}>
        <Text>{`A:${m.count}`}</Text>
        <Text>{`B:${m.count}`}</Text>
      </Show>
    </View>
  );
}

export default defineApp({
  init: (): Model => ({ open: true, count: 0 }),
  view: App,
});
"#;
        let mut vfiles = BTreeMap::new();
        vfiles.insert(entry.clone(), src.to_owned());
        let cfg = PipelineConfig {
            packages_root: Some(&packages_root),
            virtual_files: Some(&vfiles),
            strict_mode: true,
            allowed_capabilities: None,
            style_vocabulary: None,
            dirty_bit_budget: DEFAULT_DIRTY_BIT_BUDGET,
            host_encoding: HostEncoding::Direct,
            verify_perceus_ownership: true,
            perceus_enabled: true,
            dirty_bits_enabled: true,
            use_reference_backend: false,
        };
        let (artifact_opt, diags) = run_full_pipeline(&entry, &cfg);
        let artifact = artifact_opt.unwrap_or_else(|| panic!("build failed: {diags:?}"));
        let mut view_plan = artifact.view_plan.expect("view_plan present");
        let show_unit = view_plan
            .units
            .iter_mut()
            .find(|u| u.label == "show_then")
            .expect("show_then unit present");
        assert_eq!(show_unit.roots.len(), 2, "expected 2 roots in <Show>");
        assert!(show_unit.frag_region_num_slot.is_some());

        // Simulate multi-root `<Show>` residue bug by dropping destroy cleanup for the 2nd root!
        let second_root_slot = match show_unit.roots[1] {
            PlannedRoot::NodeSlot { slot, .. } => slot,
            other => panic!("expected NodeSlot for 2nd root, got {other:?}"),
        };
        show_unit.emitted_cleanups.retain(|c| {
            !matches!(
                c,
                PlannedCleanup::DestroyNode {
                    node_slot,
                    always: false
                } if *node_slot == second_root_slot
            )
        });
        let errs = verify_view_plan(&view_plan, &empty_dirty())
            .expect_err("ViewPlanVerifier must catch simulated multi-root <Show> residue");
        assert!(
            errs.iter()
                .any(|m| m.contains("unmount lifecycle symmetry")),
            "unexpected errors: {errs:?}"
        );
    }

    #[test]
    fn tx_plan_driven_emission_audits_workspace_examples() {
        use crate::engine::compiler::ui::view::HostEncoding;
        use crate::engine::compiler::ui::{
            DEFAULT_DIRTY_BIT_BUDGET, PipelineConfig, run_full_pipeline,
        };
        use std::path::PathBuf;

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let packages_root = manifest_dir.join("packages");
        let entries = [
            "examples/perceus-ui/tutorials/01-counter.tsx",
            "examples/perceus-ui/tutorials/02-todo.tsx",
            "examples/perceus-ui/tutorials/03-tabs-dialog.tsx",
            "examples/perceus-ui/tutorials/04-timer-subs.tsx",
            "examples/perceus-ui/tutorials/05-async-ports.tsx",
            "examples/perceus-ui/tutorials/06-navigation.tsx",
            "examples/perceus-ui/tutorials/07-spectrum-workspace.tsx",
            "examples/perceus-ui/tutorials/08-shared-outlets.tsx",
            "examples/perceus-ui/benchmarks/hero.tsx",
            "examples/perceus-ui/benchmarks/music.tsx",
            "examples/perceus-ui/benchmarks/operations.tsx",
            "examples/perceus-ui/benchmarks/stats.tsx",
            "examples/perceus-ui/stopwatch-factory/app.tsx",
        ];

        let mut total_txs = 0usize;
        let mut total_matched = 0usize;
        let mut discrepancies = Vec::new();

        for rel in entries {
            let entry = manifest_dir.join(rel);
            assert!(entry.is_file(), "expected workspace example at {rel}");
            let cfg = PipelineConfig {
                packages_root: Some(&packages_root),
                virtual_files: None,
                strict_mode: true,
                allowed_capabilities: None,
                style_vocabulary: None,
                dirty_bit_budget: DEFAULT_DIRTY_BIT_BUDGET,
                host_encoding: HostEncoding::Direct,
                verify_perceus_ownership: true,
                perceus_enabled: true,
                dirty_bits_enabled: true,
                use_reference_backend: false,
            };
            let (artifact_opt, diags) = run_full_pipeline(&entry, &cfg);
            let artifact = artifact_opt.unwrap_or_else(|| panic!("{rel} failed: {diags:?}"));
            assert!(artifact.view_plan.is_some());
            for audit in &artifact.tx_plan_audits {
                total_txs += 1;
                total_matched += audit.matched_count;
                if !audit.plan_only.is_empty() || !audit.emitted_only.is_empty() {
                    discrepancies.push(format!(
                        "{rel} :: tx `{}` (matched={}): plan_only={:?} emitted_only={:?}",
                        audit.tx_name, audit.matched_count, audit.plan_only, audit.emitted_only
                    ));
                }
            }
        }
        eprintln!(
            "TxPlan emission audit: {total_txs} txs, {total_matched} matched write sites, {} discrepancies",
            discrepancies.len()
        );
        for d in &discrepancies {
            eprintln!("  DIFF: {d}");
        }
        assert!(total_txs > 0 && total_matched > 0);
        assert!(
            discrepancies.is_empty(),
            "Unexplained TxPlan emission discrepancies:\n{}",
            discrepancies.join("\n")
        );
    }

    #[test]
    fn view_planner_has_zero_builder_or_linker_dependencies() {
        let src = include_str!("view_planner.rs");
        for forbidden in ["StackFnBuilder", "ModuleIrLinker", "KernelLocals"] {
            let code_uses: Vec<(usize, &str)> = src
                .lines()
                .enumerate()
                .filter(|(_, line)| {
                    let t = line.trim();
                    !t.starts_with("//") && t.contains(forbidden)
                })
                .collect();
            assert!(
                code_uses.is_empty(),
                "view_planner.rs must not reference `{forbidden}` in code, found: {code_uses:?}"
            );
        }
    }
}
