//! Single-frontend Transaction (`tx`) & `app.step(model)` lowering (`Implementation §2.5`, `§6.2`).
//!
//! Transforms authored `tx((d: Draft<S>, ...) => { ... })` `FunctionIr` bodies directly in place
//! (zero TS-text generation!) into `TreeUniqueInOut` pure-functional updaters over `Arg(0)`,
//! synthesizes `StackFnBuilder` 1-step `PackedStruct` & `E4` `ReuseArrayOp` helpers, performs `C3`
//! statement-boundary auto-splitting (`>= 40` statements) and `PUI802` budget checks, and emits
//! `__pui_step_one` and `__pui_app_step` (`TreeUniqueInOut`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::{
    ClosureSource, ClosureVariable, ClosureVariableKind, ClosureVariableName, TsStructSchema,
    TsTypeHint,
};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
use crate::engine::compiler::model::ir::function::{
    FunctionIr, FunctionIrOptions, FunctionKind, SuperCapabilities,
};
use crate::engine::compiler::model::ir::{FunctionId, IrConstant, IrOp, SpannedIrOp};
use crate::engine::compiler::ui::diag::UiDiagnostic;
use crate::engine::compiler::ui::dirty::{DirtyAllocation, DirtyMask};
use crate::engine::compiler::ui::emitter::{
    ForwardIrBuilder, JumpOp, ModuleClosureTarget, ModuleIrLinker, StackFnBuilder,
    clone_spanned_ir_op, ensure_closure_relay_from_module_root, ensure_ir_string_const,
    instruction_jump_target_mut,
};
use crate::engine::compiler::ui::front_end::{UiMarkKind, UiTypeExpr};
use crate::engine::compiler::ui::model::{
    DomainId, FlatArgShape, FlatScalarKind, ModelLayout, ModelType, SynthesizedCodecs,
    TxArgClassification, classify_tx_arg_type, resolve_type_for_hint, unwrap_focus_or_draft,
};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ModuleRole, ResolvedSymbol, ir_const_string,
};
use crate::engine::compiler::ui::plan::{TxExecutionMode, TxPlanEmissionAudit, TxWriteKind};
use crate::engine::compiler::ui::reference::{
    BundleModuleLinks, find_n_values_end_until, insn_stack_effect, simple_insn_stack_delta,
    split_balanced_arg_slices,
};
pub use crate::engine::compiler::ui::report::SplitFunctionRecord;
use crate::engine::compiler::ui::summary::{ModelPath, ProgramSummaries};
use crate::engine::value::JsString;

/// `(function_name, module_id, span, expect_tree_unique)` registered for `PUI801` verification.
pub type OwnershipObligation = (String, ModuleId, Span, bool);

/// Single array traversal segment inside a nested `<For>` / `<Index>` row lens.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArrayLensStep {
    pub arr_chain: Vec<String>,
    /// `Some((key_field, is_string_key))` for `<For>`, `None` for positional `<Index>`.
    pub key: Option<(String, bool)>,
}

/// Lens kind targeting a sub-slice of `Model` when a transaction is dispatched (`Implementation §2.5`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LensKind {
    /// `lens_id == 0`: root `Model` (`tx(m, ...)`).
    Root,
    /// Static field chain from root `Model` (`tx(m.a.b, ...)`).
    StructPath(Vec<String>),
    /// Keyed `<For>` row lens (`tx(item, ...)` inside `<For each={m.a.items} key={(it) => it.id}>`).
    ArrayRowByKey {
        arr_chain: Vec<String>,
        key_field: String,
        is_string_key: bool,
    },
    /// Positional `<Index>` row lens (`tx(item, ...)` inside `<Index each={m.a.items}>`).
    ArrayRowByIndex { arr_chain: Vec<String> },
    /// Multi-level nested `<For>` / `<Index>` row lens (e.g. `m.groups[g.id].members[mb.code]`)
    /// or row sub-field slice (`m.items[it.id].sub`).
    NestedArrayPath {
        levels: Vec<ArrayLensStep>,
        tail_fields: Vec<String>,
    },
}

#[derive(Clone, Debug)]
pub struct CompiledLens {
    pub lens_id: u16,
    pub kind: LensKind,
    pub slice_type: ModelType,
}

/// Registry of lenses shared between `view.rs` (which discovers dispatch sites) and `tx.rs` (which emits `step`).
#[derive(Clone, Debug)]
pub struct LensRegistry {
    pub lenses: Vec<CompiledLens>,
    by_kind: BTreeMap<LensKind, u16>,
}

impl LensRegistry {
    #[must_use]
    pub fn new(root_type: Option<ModelType>) -> Self {
        let mut lenses = Vec::new();
        let mut by_kind = BTreeMap::new();
        if let Some(rt) = root_type {
            lenses.push(CompiledLens {
                lens_id: 0,
                kind: LensKind::Root,
                slice_type: rt,
            });
            by_kind.insert(LensKind::Root, 0);
        }
        Self { lenses, by_kind }
    }

    pub fn intern(&mut self, kind: LensKind, slice_type: ModelType) -> u16 {
        if let Some(&existing) = self.by_kind.get(&kind) {
            return existing;
        }
        let id = u16::try_from(self.lenses.len()).unwrap_or(u16::MAX);
        self.lenses.push(CompiledLens {
            lens_id: id,
            kind: kind.clone(),
            slice_type,
        });
        self.by_kind.insert(kind, id);
        id
    }
}

/// Bundle-level dirty-mask word locals and per-array-path mounted `<For>` region lists.
#[derive(Clone, Debug)]
pub struct DirtyRuntimeSlots {
    /// `domain_words[dom_id][word_idx]` -> `bundle_fn` SMI number local slot (`0..31` bits).
    pub domain_words: Vec<Vec<u16>>,
    /// Distinct linear array paths `arr_chain -> (path_id, regions_array_bundle_local)`.
    pub array_path_regions: BTreeMap<Vec<String>, (usize, u16)>,
    /// Synthesized helper `__pui_notify_array_dirty_row(regs: number[], rowIdx: number): void`.
    pub notify_dirty_row_local: u16,
    /// Per-frame bitmask tracking whether structural array removals (bit 0) and additions (bit 1)
    /// both occurred in the same tick (`=== 3` means a removed key may have been re-added with new data).
    pub array_struct_flags_local: u16,
}

impl DirtyRuntimeSlots {
    pub fn allocate(
        dirty: &DirtyAllocation,
        linker: &mut ModuleIrLinker,
        links: &BundleModuleLinks,
        prog: &LinkedProgram,
        schemas: Option<Rc<[TsStructSchema]>>,
    ) -> Result<(Self, Vec<(u16, u32)>), String> {
        let mut domain_words = Vec::with_capacity(dirty.domains.len());
        for dom in &dirty.domains {
            let wc = dom.word_count.max(1);
            let mut words = Vec::with_capacity(wc);
            for w in 0..wc {
                let name = format!("__pui_d{}_w{w}", dom.domain_id);
                let loc =
                    linker
                        .bundle
                        .alloc_local(Some(&name), false, false, TsTypeHint::Number)?;
                linker.bundle.push_i32(0);
                linker.bundle.emit(Instruction::PutLocal(loc));
                words.push(loc);
            }
            domain_words.push(words);
        }

        // Synthesize `__pui_notify_dirty_row(regs, rowIdx)` calling `__pui_markRowDirty(regs[i], rowIdx)`
        let mark_row_dirty_loc = links.lookup_framework_export(prog, "__pui_markRowDirty")?;
        let notify_loc = linker.bundle.alloc_local(
            Some("__pui_notify_dirty_row"),
            false,
            false,
            TsTypeHint::Unknown,
        )?;
        let mut nb = StackFnBuilder::new(Some("__pui_notify_dirty_row"));
        nb.add_param("regs", TsTypeHint::Unknown)?;
        nb.add_param("rowIdx", TsTypeHint::Number)?;
        let i_loc = nb.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
        let n_loc = nb.alloc_local(Some("n"), false, false, TsTypeHint::Number)?;
        let mrd_cv =
            nb.capture_parent_local(mark_row_dirty_loc, "__pui_markRowDirty", false, false)?;
        nb.push_i32(0);
        nb.emit(Instruction::PutLocal(i_loc));
        nb.emit(Instruction::GetArg(0));
        nb.get_field("length")?;
        nb.emit(Instruction::PutLocal(n_loc));
        let top = nb.new_label();
        let end = nb.new_label();
        nb.bind_label(top)?;
        nb.emit(Instruction::GetLocal(i_loc));
        nb.emit(Instruction::GetLocal(n_loc));
        nb.emit(Instruction::Lt);
        nb.emit_jump(JumpOp::IfFalse, end);
        nb.emit(Instruction::GetVarRef(mrd_cv));
        nb.emit(Instruction::GetArg(0));
        nb.emit(Instruction::GetLocal(i_loc));
        nb.emit(Instruction::GetArrayEl);
        nb.emit(Instruction::GetArg(1));
        nb.emit(Instruction::Call(2));
        nb.emit(Instruction::Drop);
        nb.emit(Instruction::GetLocal(i_loc));
        nb.push_i32(1);
        nb.emit(Instruction::Add);
        nb.emit(Instruction::PutLocal(i_loc));
        nb.emit_jump(JumpOp::Goto, top);
        nb.bind_label(end)?;
        nb.emit(Instruction::Undefined);
        nb.emit(Instruction::Return);
        let notify_fn = nb.finish("__pui_tx.ts", schemas)?;
        let notify_c = linker.bundle.add_child(notify_fn)?;

        let array_struct_flags_local =
            linker
                .bundle
                .alloc_local(Some("__pui_arr_sf"), false, false, TsTypeHint::Number)?;
        linker.bundle.push_i32(0);
        linker
            .bundle
            .emit(Instruction::PutLocal(array_struct_flags_local));

        Ok((
            Self {
                domain_words,
                array_path_regions: BTreeMap::new(),
                notify_dirty_row_local: notify_loc,
                array_struct_flags_local,
            },
            vec![(notify_loc, notify_c)],
        ))
    }

    pub fn ensure_array_path_regions(
        &mut self,
        arr_chain: &[String],
        linker: &mut ModuleIrLinker,
    ) -> Result<(usize, u16), String> {
        if let Some(&entry) = self.array_path_regions.get(arr_chain) {
            return Ok(entry);
        }
        let id = self.array_path_regions.len();
        let name = format!("__pui_arr_regs_{id}");
        let loc = linker
            .bundle
            .alloc_local(Some(&name), false, false, TsTypeHint::Unknown)?;
        linker.bundle.emit(Instruction::ArrayFrom(0));
        linker.bundle.emit(Instruction::PutLocal(loc));
        self.array_path_regions
            .insert(arr_chain.to_vec(), (id, loc));
        Ok((id, loc))
    }

    /// Emit `d_w = 0` across all domains after `app.view(model)` finishes a frame!
    pub fn emit_clear_all_words(&self, b: &mut StackFnBuilder) -> Result<(), String> {
        for (dom_id, words) in self.domain_words.iter().enumerate() {
            for (w_idx, &w_loc) in words.iter().enumerate() {
                let name = format!("__pui_d{dom_id}_w{w_idx}");
                let cv = b.capture_parent_local(w_loc, &name, false, false)?;
                b.push_i32(0);
                b.emit(Instruction::PutVarRef(cv));
            }
        }
        let sf_cv =
            b.capture_parent_local(self.array_struct_flags_local, "__pui_arr_sf", false, false)?;
        b.push_i32(0);
        b.emit(Instruction::PutVarRef(sf_cv));
        Ok(())
    }

    /// Emit `d_w = all_ones` across all domains (used on `init()` and `recover()`).
    pub fn emit_mark_all_words_dirty(
        &self,
        dirty: &DirtyAllocation,
        b: &mut StackFnBuilder,
    ) -> Result<(), String> {
        for (dom_id, words) in self.domain_words.iter().enumerate() {
            let total_bits = dirty
                .domains
                .get(dom_id)
                .map_or(1, |d| d.classes.len().max(1));
            let all_mask = DirtyMask::all(total_bits, words.len());
            for (w_idx, &w_loc) in words.iter().enumerate() {
                let mask_val = all_mask.words.get(w_idx).copied().unwrap_or(0) as i32;
                if mask_val != 0 {
                    let name = format!("__pui_d{dom_id}_w{w_idx}");
                    let cv = b.capture_parent_local(w_loc, &name, false, false)?;
                    b.push_i32(mask_val);
                    b.emit(Instruction::PutVarRef(cv));
                }
            }
        }
        let sf_cv =
            b.capture_parent_local(self.array_struct_flags_local, "__pui_arr_sf", false, false)?;
        b.push_i32(3);
        b.emit(Instruction::PutVarRef(sf_cv));
        Ok(())
    }
}

/// Dispatch metadata for one compiled `tx(...)`.
#[derive(Clone, Debug)]
pub struct CompiledTxMeta {
    pub tx_idx: usize,
    pub tx_id: u16,
    pub name: String,
    pub compiled_fn_name: String,
    /// `bundle_fn` local slot holding the `TreeUniqueInOut` compiled updater `(slice, p1, ..., [fx]) => slice`.
    pub compiled_fn_local: u16,
    pub domain_id: DomainId,
    pub slice_type: ModelType,
    pub user_arg_shapes: Vec<Option<FlatArgShape>>,
    pub flat_arg_slots: usize,
    pub has_fx_param: bool,
    pub shapes_emitted: Vec<String>,
}

/// Complete compiled transaction artifacts ready for `view.rs` and `codegen.rs`.
pub struct CompiledTransactions {
    pub txs: Vec<CompiledTxMeta>,
    /// Map `tx_id` (`1..=N`) -> index in `txs`.
    pub by_tx_id: BTreeMap<u16, usize>,
    /// Pending `(bundle_local, child_const_idx)` function initializers to emit into `linker.bundle`.
    pub fn_inits: Vec<(u16, u32)>,
    /// Extra `(mod_id, root_cv_idx -> bundle_local)` synthetic closures added to authored modules during IR rewriting.
    pub extra_module_closures: BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    pub split_functions: Vec<SplitFunctionRecord>,
    pub ownership_obligations: Vec<OwnershipObligation>,
    pub plan_audits: Vec<TxPlanEmissionAudit>,
}

#[must_use]
pub fn sanitize_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "anon".to_owned()
    } else {
        out
    }
}

// ============================================================================
// Synthesized `TreeUniqueInOut` Path & Array Updaters Cache
// ============================================================================

struct UpdaterCache<'a> {
    layout: &'a ModelLayout,
    schemas: Option<Rc<[TsStructSchema]>>,
    linker: &'a mut ModuleIrLinker,
    fn_inits: Vec<(u16, u32)>,
    obligations: Vec<OwnershipObligation>,
    /// `(base_type, field_name) -> (fn_name, bundle_local)` for 1-step `{ ...s, f: val }`
    field_setters: BTreeMap<(ModelType, String), (String, u16)>,
    /// `(root_type, field_chain) -> (fn_name, bundle_local)` for `(root, val) => root`
    path_setters: BTreeMap<(ModelType, Vec<String>), (String, u16)>,
    /// `(elem_type, op_tag) -> (fn_name, bundle_local)` for 1-step array operations
    array_ops: BTreeMap<(ModelType, String), (String, u16)>,
    /// `(root_type, arr_chain, op_tag) -> (fn_name, bundle_local)` for nested array ops on `root.a.b`
    nested_array_ops: BTreeMap<(ModelType, Vec<String>, String), (String, u16)>,
    /// `(root_type, arr_chain, elem_field_chain) -> (fn_name, bundle_local)` for `(root, idx, val) => root`
    #[allow(clippy::type_complexity)]
    array_elem_field_setters: BTreeMap<(ModelType, Vec<String>, Vec<String>), (String, u16)>,
    /// `(root_type, arr_chain, elem_updater_name) -> (fn_name, bundle_local)` for `(root, idx, ...args) => root`
    #[allow(clippy::type_complexity)]
    wrapped_elem_updaters: BTreeMap<(ModelType, Vec<String>, String), (String, u16)>,
    /// Lazy in-place `DraftArray` method helpers (`clear`, `truncate`, `insert`, `removeAt`, `removeWhere`, `swap`, `move`, `set`)
    /// synthesized only when used inside `App` helpers or unrewritten alias expressions (0 bytes when unused).
    draft_array_helpers: BTreeMap<String, (String, u16)>,
    next_uid: usize,
}

impl<'a> UpdaterCache<'a> {
    fn new(
        layout: &'a ModelLayout,
        schemas: Option<Rc<[TsStructSchema]>>,
        linker: &'a mut ModuleIrLinker,
    ) -> Self {
        Self {
            layout,
            schemas,
            linker,
            fn_inits: Vec::new(),
            obligations: Vec::new(),
            field_setters: BTreeMap::new(),
            path_setters: BTreeMap::new(),
            array_ops: BTreeMap::new(),
            nested_array_ops: BTreeMap::new(),
            array_elem_field_setters: BTreeMap::new(),
            wrapped_elem_updaters: BTreeMap::new(),
            draft_array_helpers: BTreeMap::new(),
            next_uid: 0,
        }
    }

    fn register_fn(
        &mut self,
        name: String,
        func: crate::engine::code::function::UnlinkedFunction,
        mod_id: ModuleId,
        span: Span,
        verify_unique: bool,
    ) -> Result<(String, u16), String> {
        let loc = self
            .linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let c_idx = self.linker.bundle.add_child(func)?;
        self.fn_inits.push((loc, c_idx));
        if verify_unique {
            self.obligations.push((name.clone(), mod_id, span, true));
        }
        Ok((name, loc))
    }

    /// 1-step field setter `(s: base_ty, val: field_ty) => s` (`TreeUniqueInOut`).
    /// Uses 2-instruction in-place `SetPackedSlot` whenever `base_ty` is a `PackedStruct`
    /// and `field` is a non-linear scalar/primitive/shared slot!
    fn ensure_1step_field_setter(
        &mut self,
        base_ty: &ModelType,
        field: &str,
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16), String> {
        let key = (base_ty.clone(), field.to_owned());
        if let Some(existing) = self.field_setters.get(&key) {
            return Ok(existing.clone());
        }
        let uid = self.next_uid;
        self.next_uid += 1;
        let fn_name = format!("$s{uid}");
        let base_hint = self.layout.ts_hint_for(base_ty);
        let fast_packed_field_hint = if matches!(base_ty, ModelType::Struct(sid) if self.layout.structs[*sid].ts_schema_id.is_some())
        {
            self.layout
                .resolve_single_field(base_ty, field)
                .filter(|fty| {
                    matches!(
                        fty,
                        ModelType::Number
                            | ModelType::Boolean
                            | ModelType::String
                            | ModelType::StringEnum(_)
                            | ModelType::Shared
                    )
                })
                .map(|fty| self.layout.ts_hint_for(&fty))
        } else {
            None
        };

        let mut b = StackFnBuilder::new(Some(&fn_name));
        b.add_param("s", base_hint)?;
        if let Some(field_hint) = fast_packed_field_hint {
            b.add_param("v", field_hint)?;
            b.set_return_hint(base_hint);
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::GetArg(1));
            b.put_field(field)?;
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Return);
        } else {
            b.add_param("v", TsTypeHint::Unknown)?;
            b.set_return_hint(base_hint);
            b.emit(Instruction::Object);
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::CopyDataProperties);
            b.emit(Instruction::GetArg(1));
            b.define_field(field)?;
            b.emit(Instruction::Return);
        }
        let uf = b.finish("__pui_tx.ts", self.schemas.clone())?;
        let pair = self.register_fn(fn_name, uf, mod_id, span, base_ty.is_linear_heap())?;
        self.field_setters.insert(key, pair.clone());
        Ok(pair)
    }

    /// Arbitrary-depth path setter `(root: root_ty, val: leaf_ty) => root_ty` (`TreeUniqueInOut`).
    pub fn ensure_path_setter(
        &mut self,
        root_ty: &ModelType,
        chain: &[String],
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16), String> {
        debug_assert!(!chain.is_empty());
        if chain.len() == 1 {
            return self.ensure_1step_field_setter(root_ty, &chain[0], mod_id, span);
        }
        let key = (root_ty.clone(), chain.to_vec());
        if let Some(existing) = self.path_setters.get(&key) {
            return Ok(existing.clone());
        }
        let head = &chain[0];
        let child_ty = self
            .layout
            .resolve_single_field(root_ty, head)
            .unwrap_or(ModelType::PermissivePlain);
        let (child_fn_name, child_fn_loc) =
            self.ensure_path_setter(&child_ty, &chain[1..], mod_id, span)?;
        let uid = self.next_uid;
        self.next_uid += 1;
        let fn_name = format!("$p{uid}");
        let root_hint = self.layout.ts_hint_for(root_ty);

        let mut b = StackFnBuilder::new(Some(&fn_name));
        b.add_param("s", root_hint)?;
        b.add_param("v", TsTypeHint::Unknown)?;
        b.set_return_hint(root_hint);
        let child_cv = b.capture_parent_local(child_fn_loc, &child_fn_name, false, false)?;
        // `return { ...s, [head]: childSetter(s[head], v) }` -> `NestedFieldUpdate::LinearCall`!
        b.emit(Instruction::Object);
        b.emit(Instruction::GetArg(0));
        b.emit(Instruction::CopyDataProperties);
        b.emit(Instruction::GetVarRef(child_cv));
        b.emit(Instruction::GetArg(0));
        b.get_field(head)?;
        b.emit(Instruction::GetArg(1));
        b.emit(Instruction::Call(2));
        b.define_field(head)?;
        b.emit(Instruction::Return);
        let uf = b.finish("__pui_tx.ts", self.schemas.clone())?;
        let pair = self.register_fn(fn_name, uf, mod_id, span, root_ty.is_linear_heap())?;
        self.path_setters.insert(key, pair.clone());
        Ok(pair)
    }

    /// Wrap any `TreeUniqueInOut` child updater `(child, a1..aK) => child` along `chain` from `root_ty`!
    pub fn wrap_updater_along_struct_chain(
        &mut self,
        root_ty: &ModelType,
        chain: &[String],
        leaf_fn_name: &str,
        leaf_fn_loc: u16,
        extra_arg_hints: &[TsTypeHint],
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16), String> {
        if chain.is_empty() {
            return Ok((leaf_fn_name.to_owned(), leaf_fn_loc));
        }
        let head = &chain[0];
        let child_ty = self
            .layout
            .resolve_single_field(root_ty, head)
            .unwrap_or(ModelType::PermissivePlain);
        let (sub_name, sub_loc) = self.wrap_updater_along_struct_chain(
            &child_ty,
            &chain[1..],
            leaf_fn_name,
            leaf_fn_loc,
            extra_arg_hints,
            mod_id,
            span,
        )?;

        let uid = self.next_uid;
        self.next_uid += 1;
        let fn_name = format!("$w{uid}");
        let root_hint = self.layout.ts_hint_for(root_ty);
        let mut b = StackFnBuilder::new(Some(&fn_name));
        b.add_param("s", root_hint)?;
        for (i, &ah) in extra_arg_hints.iter().enumerate() {
            b.add_param(&format!("a{i}"), ah)?;
        }
        b.set_return_hint(root_hint);
        let sub_cv = b.capture_parent_local(sub_loc, &sub_name, false, false)?;
        b.emit(Instruction::Object);
        b.emit(Instruction::GetArg(0));
        b.emit(Instruction::CopyDataProperties);
        b.emit(Instruction::GetVarRef(sub_cv));
        b.emit(Instruction::GetArg(0));
        b.get_field(head)?;
        for i in 0..extra_arg_hints.len() {
            b.emit(Instruction::GetArg((i + 1) as u16));
        }
        b.emit(Instruction::Call((1 + extra_arg_hints.len()) as u16));
        b.define_field(head)?;
        b.emit(Instruction::Return);
        let uf = b.finish("__pui_tx.ts", self.schemas.clone())?;
        self.register_fn(fn_name, uf, mod_id, span, root_ty.is_linear_heap())
    }

    /// 1-step `E4` `ReuseArrayOp` helper on `(arr: Elem[], ...args) => Elem[]` (`TreeUniqueInOut`).
    fn ensure_1step_array_op(
        &mut self,
        arr_ty: &ModelType,
        op: &str,
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16, Vec<TsTypeHint>), String> {
        let elem_ty = match arr_ty {
            ModelType::Array(inner) => (**inner).clone(),
            _ => ModelType::PermissivePlain,
        };
        let arr_hint = self.layout.ts_hint_for(arr_ty);
        let extra_hints: Vec<TsTypeHint> = match op {
            "push" | "unshift" => vec![TsTypeHint::Unknown],
            "pop" | "shift" | "clear" | "reverse" => vec![],
            "truncate" | "removeAt" => vec![TsTypeHint::Number],
            "insert" | "set" => vec![TsTypeHint::Number, TsTypeHint::Unknown],
            "swap" | "move" => vec![TsTypeHint::Number, TsTypeHint::Number],
            "removeWhere" => vec![TsTypeHint::Unknown],
            _ => return Err(format!("unsupported 1-step linear array op `{op}`")),
        };

        let key = (arr_ty.clone(), op.to_owned());
        if let Some((n, l)) = self.array_ops.get(&key) {
            return Ok((n.clone(), *l, extra_hints));
        }

        // If `removeWhere`, ensure `removeAt` exists first so `removeWhere` can call it via `CallLinear`!
        let remove_at_dep = if op == "removeWhere" {
            Some(self.ensure_1step_array_op(arr_ty, "removeAt", mod_id, span)?)
        } else {
            None
        };
        // If `move` or `reverse`, ensure `swap` exists first so it shifts via linear in-place swaps!
        let swap_dep = if matches!(op, "move" | "reverse") {
            Some(self.ensure_1step_array_op(arr_ty, "swap", mod_id, span)?)
        } else {
            None
        };
        let range_err_gcv = if matches!(op, "removeAt" | "swap" | "move") {
            Some(self.linker.ensure_global("RangeError")?)
        } else {
            None
        };
        let shared_globals = if matches!(arr_ty, ModelType::Shared) && op == "set" {
            Some((
                self.linker.ensure_global("Array")?,
                self.linker.ensure_global("Object")?,
            ))
        } else {
            None
        };

        let uid = self.next_uid;
        self.next_uid += 1;
        let fn_name = format!("$a{uid}");
        let mut b = StackFnBuilder::new(Some(&fn_name));
        b.add_param("arr", arr_hint)?;
        for (i, &h) in extra_hints.iter().enumerate() {
            b.add_param(&format!("a{i}"), h)?;
        }
        b.set_return_hint(arr_hint);
        let _ = elem_ty;

        match op {
            "push" => {
                b.emit_reuse_array_push(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    |b2| {
                        b2.emit(Instruction::GetArg(1));
                        Ok(())
                    },
                )?;
                b.emit(Instruction::Return);
            }
            "pop" => {
                let empty_lbl = b.new_label();
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.push_i32(0);
                b.emit(Instruction::Lte);
                b.emit_jump(JumpOp::IfTrue, empty_lbl);
                b.emit_reuse_array_pop(|b2| {
                    b2.emit(Instruction::GetArg(0));
                    Ok(())
                })?;
                b.emit(Instruction::Return);
                b.bind_label(empty_lbl)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Return);
            }
            "clear" => {
                b.emit_reuse_array_truncate(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    |b2| {
                        b2.push_i32(0);
                        Ok(())
                    },
                )?;
                b.emit(Instruction::Return);
            }
            "truncate" => {
                let cl_loc = b.alloc_local(Some("cl"), false, false, TsTypeHint::Number)?;
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::PutLocal(cl_loc));
                let non_neg = b.new_label();
                b.emit(Instruction::GetLocal(cl_loc));
                b.push_i32(0);
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, non_neg);
                b.push_i32(0);
                b.emit(Instruction::PutLocal(cl_loc));
                b.bind_label(non_neg)?;
                let skip_trunc = b.new_label();
                b.emit(Instruction::GetLocal(cl_loc));
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfTrue, skip_trunc);
                b.emit_reuse_array_truncate(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    |b2| {
                        b2.emit(Instruction::GetLocal(cl_loc));
                        Ok(())
                    },
                )?;
                b.emit(Instruction::Return);
                b.bind_label(skip_trunc)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Return);
            }
            "insert" => {
                // Match Reference `Math.max(0, Math.min(a.length, index | 0))`!
                let cl_loc = b.alloc_local(Some("cl"), false, false, TsTypeHint::Number)?;
                let len_loc = b.alloc_local(Some("len"), false, false, TsTypeHint::Number)?;
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::PutLocal(len_loc));
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::PutLocal(cl_loc));
                let non_neg = b.new_label();
                b.emit(Instruction::GetLocal(cl_loc));
                b.push_i32(0);
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, non_neg);
                b.push_i32(0);
                b.emit(Instruction::PutLocal(cl_loc));
                b.bind_label(non_neg)?;
                let in_cap = b.new_label();
                b.emit(Instruction::GetLocal(cl_loc));
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::Gt);
                b.emit_jump(JumpOp::IfFalse, in_cap);
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::PutLocal(cl_loc));
                b.bind_label(in_cap)?;
                b.emit_reuse_array_insert(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    |b2| {
                        b2.emit(Instruction::GetLocal(cl_loc));
                        Ok(())
                    },
                    |b2| {
                        b2.emit(Instruction::GetArg(2));
                        Ok(())
                    },
                )?;
                b.emit(Instruction::Return);
            }
            "unshift" => {
                b.emit_reuse_array_insert(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    |b2| {
                        b2.push_i32(0);
                        Ok(())
                    },
                    |b2| {
                        b2.emit(Instruction::GetArg(1));
                        Ok(())
                    },
                )?;
                b.emit(Instruction::Return);
            }
            "removeAt" => {
                let re_cv =
                    b.capture_parent_global(range_err_gcv.expect("RangeError"), "RangeError")?;
                let oob = b.new_label();
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit_reuse_array_remove_at(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    |b2| {
                        b2.emit(Instruction::GetArg(1));
                        Ok(())
                    },
                )?;
                b.emit(Instruction::Return);
                b.bind_label(oob)?;
                b.emit(Instruction::GetVar(re_cv));
                b.push_str("Perceus-UI: removeAt out of bounds")?;
                b.emit(Instruction::Call(1));
                b.emit(Instruction::Throw);
            }
            "shift" => {
                let empty_lbl = b.new_label();
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.push_i32(0);
                b.emit(Instruction::Lte);
                b.emit_jump(JumpOp::IfTrue, empty_lbl);
                b.emit_reuse_array_remove_at(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    |b2| {
                        b2.push_i32(0);
                        Ok(())
                    },
                )?;
                b.emit(Instruction::Return);
                b.bind_label(empty_lbl)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Return);
            }
            "set" => {
                if let Some((arr_g, obj_g)) = shared_globals {
                    // Copy-on-write index write for `Shared<T>` islands (`programming-model.md` §3.6).
                    let arr_cv = b.capture_parent_global(arr_g, "Array")?;
                    let obj_cv = b.capture_parent_global(obj_g, "Object")?;
                    let copy_loc = b.alloc_local(Some("cp"), false, false, TsTypeHint::Unknown)?;
                    let not_arr = b.new_label();
                    let do_set = b.new_label();

                    b.emit(Instruction::GetVar(arr_cv));
                    b.get_field2("isArray")?;
                    b.emit(Instruction::GetArg(0));
                    b.emit(Instruction::CallMethod(1));
                    b.emit_jump(JumpOp::IfFalse, not_arr);

                    b.emit(Instruction::GetArg(0));
                    b.get_field2("slice")?;
                    b.emit(Instruction::CallMethod(0));
                    b.emit(Instruction::PutLocal(copy_loc));
                    b.emit_jump(JumpOp::Goto, do_set);

                    b.bind_label(not_arr)?;
                    b.emit(Instruction::GetVar(obj_cv));
                    b.get_field2("assign")?;
                    b.emit(Instruction::Object);
                    b.emit(Instruction::GetArg(0));
                    b.emit(Instruction::CallMethod(2));
                    b.emit(Instruction::PutLocal(copy_loc));

                    b.bind_label(do_set)?;
                    b.emit(Instruction::GetLocal(copy_loc));
                    b.emit(Instruction::GetArg(1));
                    b.emit(Instruction::GetArg(2));
                    b.emit(Instruction::PutArrayEl);
                    b.emit(Instruction::GetLocal(copy_loc));
                    b.emit(Instruction::Return);
                } else {
                    b.emit_reuse_array_with(
                        |b2| {
                            b2.emit(Instruction::GetArg(0));
                            Ok(())
                        },
                        |b2| {
                            b2.emit(Instruction::GetArg(1));
                            Ok(())
                        },
                        |b2| {
                            b2.emit(Instruction::GetArg(2));
                            Ok(())
                        },
                    )?;
                    b.emit(Instruction::Return);
                }
            }
            "swap" => {
                let re_cv =
                    b.capture_parent_global(range_err_gcv.expect("RangeError"), "RangeError")?;
                let len_loc = b.alloc_local(Some("len"), false, false, TsTypeHint::Number)?;
                let oob = b.new_label();
                let same = b.new_label();

                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::PutLocal(len_loc));

                // Strict bounds check before `i === j` short-circuit (matches Reference `RangeError`).
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit(Instruction::GetArg(2));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, oob);

                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, same);

                b.emit_reuse_array_swap(
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        Ok(())
                    },
                    Instruction::GetArg(1),
                    Instruction::GetArg(2),
                )?;
                b.emit(Instruction::Return);

                b.bind_label(same)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Return);

                b.bind_label(oob)?;
                b.emit(Instruction::GetVar(re_cv));
                b.push_str("Perceus-UI: swap out of bounds")?;
                b.emit(Instruction::Call(1));
                b.emit(Instruction::Throw);
            }
            "reverse" => {
                let (swap_name, swap_loc, _) = swap_dep.expect("swap synthesized");
                let swap_cv = b.capture_parent_local(swap_loc, &swap_name, false, false)?;
                let lo_loc = b.alloc_local(Some("lo"), false, false, TsTypeHint::Number)?;
                let hi_loc = b.alloc_local(Some("hi"), false, false, TsTypeHint::Number)?;
                let top = b.new_label();
                let done = b.new_label();

                b.push_i32(0);
                b.emit(Instruction::PutLocal(lo_loc));
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::PutLocal(hi_loc));

                b.bind_label(top)?;
                b.emit(Instruction::GetLocal(lo_loc));
                b.emit(Instruction::GetLocal(hi_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, done);

                b.emit(Instruction::GetVarRef(swap_cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(lo_loc));
                b.emit(Instruction::GetLocal(hi_loc));
                b.emit(Instruction::Call(3));
                b.emit(Instruction::PutArg(0));

                b.emit(Instruction::GetLocal(lo_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(lo_loc));
                b.emit(Instruction::GetLocal(hi_loc));
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::PutLocal(hi_loc));
                b.emit_jump(JumpOp::Goto, top);

                b.bind_label(done)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Return);
            }
            "move" => {
                let re_cv =
                    b.capture_parent_global(range_err_gcv.expect("RangeError"), "RangeError")?;
                let (swap_name, swap_loc, _) = swap_dep.expect("swap synthesized");
                let swap_cv = b.capture_parent_local(swap_loc, &swap_name, false, false)?;
                let len_loc = b.alloc_local(Some("len"), false, false, TsTypeHint::Number)?;
                let k_loc = b.alloc_local(Some("k"), false, false, TsTypeHint::Number)?;

                let oob = b.new_label();
                let done = b.new_label();
                let fwd_top = b.new_label();
                let bwd_top = b.new_label();

                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::PutLocal(len_loc));

                // Strict bounds check before `from === to` short-circuit (matches Reference `RangeError`).
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit(Instruction::GetArg(2));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfFalse, oob);
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, oob);

                // Truncate in-bounds fractional indices toward zero (matches Reference `splice`).
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::PutArg(1));
                b.emit(Instruction::GetArg(2));
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::PutArg(2));

                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, done);

                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::PutLocal(k_loc));

                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, bwd_top);

                // Forward shift: from < to -> swap(k, k + 1) while k < to
                b.bind_label(fwd_top)?;
                b.emit(Instruction::GetLocal(k_loc));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, done);

                b.emit(Instruction::GetVarRef(swap_cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(k_loc));
                b.emit(Instruction::GetLocal(k_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::Call(3));
                b.emit(Instruction::PutArg(0));

                b.emit(Instruction::GetLocal(k_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(k_loc));
                b.emit_jump(JumpOp::Goto, fwd_top);

                // Backward shift: from > to -> swap(k, k - 1) while k > to
                b.bind_label(bwd_top)?;
                b.emit(Instruction::GetLocal(k_loc));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::Gt);
                b.emit_jump(JumpOp::IfFalse, done);

                b.emit(Instruction::GetVarRef(swap_cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(k_loc));
                b.emit(Instruction::GetLocal(k_loc));
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::Call(3));
                b.emit(Instruction::PutArg(0));

                b.emit(Instruction::GetLocal(k_loc));
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::PutLocal(k_loc));
                b.emit_jump(JumpOp::Goto, bwd_top);

                b.bind_label(done)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Return);

                b.bind_label(oob)?;
                b.emit(Instruction::GetVar(re_cv));
                b.push_str("Perceus-UI: move out of bounds")?;
                b.emit(Instruction::Call(1));
                b.emit(Instruction::Throw);
            }
            "removeWhere" => {
                let (rem_name, rem_loc, _) = remove_at_dep.expect("removeAt synthesized");
                let rem_cv = b.capture_parent_local(rem_loc, &rem_name, false, false)?;
                let i_loc = b.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::PutLocal(i_loc));

                let top = b.new_label();
                let end = b.new_label();
                b.bind_label(top)?;
                b.emit(Instruction::GetLocal(i_loc));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfFalse, end);

                let keep = b.new_label();
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::Call(2));
                b.emit_jump(JumpOp::IfFalse, keep);

                b.emit(Instruction::GetVarRef(rem_cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::Call(2));
                b.emit(Instruction::PutArg(0));

                b.bind_label(keep)?;
                b.emit(Instruction::GetLocal(i_loc));
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::PutLocal(i_loc));
                b.emit_jump(JumpOp::Goto, top);

                b.bind_label(end)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Return);
            }
            _ => unreachable!(),
        }

        let uf = b.finish("__pui_tx.ts", self.schemas.clone())?;
        let (reg_name, reg_loc) =
            self.register_fn(fn_name, uf, mod_id, span, arr_ty.is_linear_heap())?;
        self.array_ops.insert(key, (reg_name.clone(), reg_loc));
        Ok((reg_name, reg_loc, extra_hints))
    }

    /// Lazily synthesize an in-place `DraftArray` method helper (`clear`, `truncate`, `insert`,
    /// `removeAt`, `removeWhere`, `swap`, `move`, `set`) for use inside `Draft` helpers or
    /// unrewritten alias expressions. Checks `Array.isArray(a)` first so non-array objects
    /// (e.g. `Map.set`/`Set.clear`) keep their native methods.
    pub fn ensure_in_place_draft_array_helper(
        &mut self,
        op: &str,
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16), String> {
        if let Some(existing) = self.draft_array_helpers.get(op) {
            return Ok(existing.clone());
        }
        let fn_name = format!("__pui_draft_{op}");
        let arr_g = self.linker.ensure_global("Array")?;
        let mut b = StackFnBuilder::new(Some(&fn_name));
        let arr_cv = b.capture_parent_global(arr_g, "Array")?;
        b.add_param("a", TsTypeHint::Unknown)?;
        let extra_argc: u16 = match op {
            "clear" => 0,
            "truncate" | "removeAt" | "removeWhere" | "sortBy" => {
                b.add_param("p1", TsTypeHint::Unknown)?;
                1
            }
            "insert" | "swap" | "move" | "set" => {
                b.add_param("p1", TsTypeHint::Unknown)?;
                b.add_param("p2", TsTypeHint::Unknown)?;
                2
            }
            _ => return Err(format!("unsupported DraftArray helper op: {op}")),
        };

        // Guard: if (!Array.isArray(a)) return a[op](...args);
        let is_arr_lbl = b.new_label();
        b.emit(Instruction::GetVar(arr_cv));
        b.get_field2("isArray")?;
        b.emit(Instruction::GetArg(0));
        b.emit(Instruction::CallMethod(1));
        b.emit_jump(JumpOp::IfTrue, is_arr_lbl);
        b.emit(Instruction::GetArg(0));
        b.get_field2(op)?;
        for i in 0..extra_argc {
            b.emit(Instruction::GetArg(1 + i));
        }
        b.emit(Instruction::CallMethod(extra_argc));
        b.emit(Instruction::Return);

        b.bind_label(is_arr_lbl)?;
        match op {
            "clear" => {
                b.emit(Instruction::GetArg(0));
                b.push_i32(0);
                b.put_field("length")?;
                b.emit(Instruction::Undefined);
                b.emit(Instruction::Return);
            }
            "truncate" => {
                let t_loc = b.alloc_local(Some("t"), false, false, TsTypeHint::Number)?;
                let non_neg = b.new_label();
                let done = b.new_label();
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::PutLocal(t_loc));
                b.emit(Instruction::GetLocal(t_loc));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfTrue, non_neg);
                b.push_i32(0);
                b.emit(Instruction::PutLocal(t_loc));
                b.bind_label(non_neg)?;
                b.emit(Instruction::GetLocal(t_loc));
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, done);
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(t_loc));
                b.put_field("length")?;
                b.bind_label(done)?;
                b.emit(Instruction::Undefined);
                b.emit(Instruction::Return);
            }
            "set" => {
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::PutArrayEl);
                b.emit(Instruction::Undefined);
                b.emit(Instruction::Return);
            }
            "insert" => {
                let idx_loc = b.alloc_local(Some("idx"), false, false, TsTypeHint::Number)?;
                let len_loc = b.alloc_local(Some("len"), false, false, TsTypeHint::Number)?;
                let ok_lo = b.new_label();
                let ok_hi = b.new_label();
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::PutLocal(len_loc));
                b.emit(Instruction::GetArg(1));
                b.push_i32(0);
                b.emit(Instruction::BitOr);
                b.emit(Instruction::PutLocal(idx_loc));
                b.emit(Instruction::GetLocal(idx_loc));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfTrue, ok_lo);
                b.push_i32(0);
                b.emit(Instruction::PutLocal(idx_loc));
                b.bind_label(ok_lo)?;
                b.emit(Instruction::GetLocal(idx_loc));
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::Lte);
                b.emit_jump(JumpOp::IfTrue, ok_hi);
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::PutLocal(idx_loc));
                b.bind_label(ok_hi)?;
                b.emit(Instruction::GetArg(0));
                b.get_field2("splice")?;
                b.emit(Instruction::GetLocal(idx_loc));
                b.push_i32(0);
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::CallMethod(3));
                b.emit(Instruction::Drop);
                b.emit(Instruction::Undefined);
                b.emit(Instruction::Return);
            }
            "removeAt" => {
                b.emit(Instruction::GetArg(0));
                b.get_field2("splice")?;
                b.emit(Instruction::GetArg(1));
                b.push_i32(1);
                b.emit(Instruction::CallMethod(2));
                b.push_i32(0);
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::Return);
            }
            "swap" => {
                let tmp_loc = b.alloc_local(Some("tmp"), false, false, TsTypeHint::Unknown)?;
                let done = b.new_label();
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, done);
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutLocal(tmp_loc));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutArrayEl);
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::GetLocal(tmp_loc));
                b.emit(Instruction::PutArrayEl);
                b.bind_label(done)?;
                b.emit(Instruction::Undefined);
                b.emit(Instruction::Return);
            }
            "move" => {
                let item_loc = b.alloc_local(Some("item"), false, false, TsTypeHint::Unknown)?;
                let done = b.new_label();
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(2));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, done);
                b.emit(Instruction::GetArg(0));
                b.get_field2("splice")?;
                b.emit(Instruction::GetArg(1));
                b.push_i32(1);
                b.emit(Instruction::CallMethod(2));
                b.push_i32(0);
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutLocal(item_loc));
                b.emit(Instruction::GetArg(0));
                b.get_field2("splice")?;
                b.emit(Instruction::GetArg(2));
                b.push_i32(0);
                b.emit(Instruction::GetLocal(item_loc));
                b.emit(Instruction::CallMethod(3));
                b.emit(Instruction::Drop);
                b.bind_label(done)?;
                b.emit(Instruction::Undefined);
                b.emit(Instruction::Return);
            }
            "removeWhere" => {
                let w_loc = b.alloc_local(Some("w"), false, false, TsTypeHint::Number)?;
                let r_loc = b.alloc_local(Some("r"), false, false, TsTypeHint::Number)?;
                let len_loc = b.alloc_local(Some("len"), false, false, TsTypeHint::Number)?;
                let top = b.new_label();
                let next = b.new_label();
                let skip_copy = b.new_label();
                let end = b.new_label();
                b.push_i32(0);
                b.emit(Instruction::PutLocal(w_loc));
                b.push_i32(0);
                b.emit(Instruction::PutLocal(r_loc));
                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::PutLocal(len_loc));
                b.bind_label(top)?;
                b.emit(Instruction::GetLocal(r_loc));
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, end);
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(r_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::GetLocal(r_loc));
                b.emit(Instruction::Call(2));
                b.emit_jump(JumpOp::IfTrue, next);
                b.emit(Instruction::GetLocal(w_loc));
                b.emit(Instruction::GetLocal(r_loc));
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfTrue, skip_copy);
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(w_loc));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(r_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutArrayEl);
                b.bind_label(skip_copy)?;
                b.emit(Instruction::GetLocal(w_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(w_loc));
                b.bind_label(next)?;
                b.emit(Instruction::GetLocal(r_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(r_loc));
                b.emit_jump(JumpOp::Goto, top);
                b.bind_label(end)?;
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(w_loc));
                b.put_field("length")?;
                b.emit(Instruction::GetLocal(len_loc));
                b.emit(Instruction::GetLocal(w_loc));
                b.emit(Instruction::Sub);
                b.emit(Instruction::Return);
            }
            "sortBy" => {
                let n_loc = b.alloc_local(Some("n"), false, false, TsTypeHint::Number)?;
                let keys_loc = b.alloc_local(Some("keys"), false, false, TsTypeHint::Unknown)?;
                let i_loc = b.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
                let j_loc = b.alloc_local(Some("j"), false, false, TsTypeHint::Number)?;
                let kv_loc = b.alloc_local(Some("kv"), false, false, TsTypeHint::Unknown)?;
                let av_loc = b.alloc_local(Some("av"), false, false, TsTypeHint::Unknown)?;
                let done = b.new_label();
                let k_top = b.new_label();
                let k_end = b.new_label();
                let o_top = b.new_label();
                let o_end = b.new_label();
                let w_top = b.new_label();
                let w_end = b.new_label();

                b.emit(Instruction::GetArg(0));
                b.get_field("length")?;
                b.emit(Instruction::PutLocal(n_loc));
                b.emit(Instruction::GetLocal(n_loc));
                b.push_i32(1);
                b.emit(Instruction::Lte);
                b.emit_jump(JumpOp::IfTrue, done);

                b.emit(Instruction::ArrayFrom(0));
                b.emit(Instruction::PutLocal(keys_loc));
                b.push_i32(0);
                b.emit(Instruction::PutLocal(i_loc));
                b.bind_label(k_top)?;
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetLocal(n_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, k_end);
                b.emit(Instruction::GetLocal(keys_loc));
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetArg(1));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::Call(1));
                b.emit(Instruction::PutArrayEl);
                b.emit(Instruction::GetLocal(i_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(i_loc));
                b.emit_jump(JumpOp::Goto, k_top);
                b.bind_label(k_end)?;

                b.push_i32(1);
                b.emit(Instruction::PutLocal(i_loc));
                b.bind_label(o_top)?;
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetLocal(n_loc));
                b.emit(Instruction::Lt);
                b.emit_jump(JumpOp::IfFalse, o_end);
                b.emit(Instruction::GetLocal(keys_loc));
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutLocal(kv_loc));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(i_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutLocal(av_loc));
                b.emit(Instruction::GetLocal(i_loc));
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::PutLocal(j_loc));
                b.bind_label(w_top)?;
                b.emit(Instruction::GetLocal(j_loc));
                b.push_i32(0);
                b.emit(Instruction::Gte);
                b.emit_jump(JumpOp::IfFalse, w_end);
                b.emit(Instruction::GetLocal(keys_loc));
                b.emit(Instruction::GetLocal(j_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::GetLocal(kv_loc));
                b.emit(Instruction::Gt);
                b.emit_jump(JumpOp::IfFalse, w_end);
                // keys[j + 1] = keys[j]
                b.emit(Instruction::GetLocal(keys_loc));
                b.emit(Instruction::GetLocal(j_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::GetLocal(keys_loc));
                b.emit(Instruction::GetLocal(j_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutArrayEl);
                // a[j + 1] = a[j]
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(j_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(j_loc));
                b.emit(Instruction::GetArrayEl);
                b.emit(Instruction::PutArrayEl);
                b.emit(Instruction::GetLocal(j_loc));
                b.push_i32(1);
                b.emit(Instruction::Sub);
                b.emit(Instruction::PutLocal(j_loc));
                b.emit_jump(JumpOp::Goto, w_top);
                b.bind_label(w_end)?;
                // keys[j + 1] = kv; a[j + 1] = av;
                b.emit(Instruction::GetLocal(keys_loc));
                b.emit(Instruction::GetLocal(j_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::GetLocal(kv_loc));
                b.emit(Instruction::PutArrayEl);
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::GetLocal(j_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::GetLocal(av_loc));
                b.emit(Instruction::PutArrayEl);
                b.emit(Instruction::GetLocal(i_loc));
                b.push_i32(1);
                b.emit(Instruction::Add);
                b.emit(Instruction::PutLocal(i_loc));
                b.emit_jump(JumpOp::Goto, o_top);
                b.bind_label(o_end)?;
                b.bind_label(done)?;
                b.emit(Instruction::Undefined);
                b.emit(Instruction::Return);
            }
            _ => unreachable!(),
        }

        let uf = b.finish("__pui_tx.ts", None)?;
        let (reg_name, reg_loc) = self.register_fn(fn_name, uf, mod_id, span, false)?;
        self.draft_array_helpers
            .insert(op.to_owned(), (reg_name.clone(), reg_loc));
        Ok((reg_name, reg_loc))
    }

    /// Nested linear array op on `root.f0...a.<op>(...args)` -> `(root, ...args) => root` (`TreeUniqueInOut`).
    pub fn ensure_nested_array_op(
        &mut self,
        root_ty: &ModelType,
        arr_chain: &[String],
        op: &str,
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16), String> {
        let key = (root_ty.clone(), arr_chain.to_vec(), op.to_owned());
        if let Some(existing) = self.nested_array_ops.get(&key) {
            return Ok(existing.clone());
        }
        let arr_ty = self
            .layout
            .resolve_field_chain(root_ty, arr_chain)
            .unwrap_or_else(|| ModelType::Array(Box::new(ModelType::PermissivePlain)));
        let (leaf_name, leaf_loc, extra_hints) =
            self.ensure_1step_array_op(&arr_ty, op, mod_id, span)?;
        let pair = self.wrap_updater_along_struct_chain(
            root_ty,
            arr_chain,
            &leaf_name,
            leaf_loc,
            &extra_hints,
            mod_id,
            span,
        )?;
        self.nested_array_ops.insert(key, pair.clone());
        Ok(pair)
    }

    /// Array element field updater `(root, idx, val) => root` for `d.f0...a[idx].g0...gk = val` (`TreeUniqueInOut`).
    pub fn ensure_array_elem_field_setter(
        &mut self,
        root_ty: &ModelType,
        arr_chain: &[String],
        elem_fields: &[String],
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16), String> {
        if elem_fields.is_empty() {
            return self.ensure_nested_array_op(root_ty, arr_chain, "set", mod_id, span);
        }
        let key = (root_ty.clone(), arr_chain.to_vec(), elem_fields.to_vec());
        if let Some(existing) = self.array_elem_field_setters.get(&key) {
            return Ok(existing.clone());
        }
        let arr_ty = self
            .layout
            .resolve_field_chain(root_ty, arr_chain)
            .unwrap_or_else(|| ModelType::Array(Box::new(ModelType::PermissivePlain)));
        let elem_ty = match &arr_ty {
            ModelType::Array(inner) => (**inner).clone(),
            _ => ModelType::PermissivePlain,
        };
        let (elem_setter_name, elem_setter_loc) =
            self.ensure_path_setter(&elem_ty, elem_fields, mod_id, span)?;
        let arr_hint = self.layout.ts_hint_for(&arr_ty);

        // 1-step array `with`: `(arr, idx, val) => arr.with(idx, elemSetter(arr[idx], val))`
        let uid = self.next_uid;
        self.next_uid += 1;
        let arr_with_name = format!("$e{uid}");
        let mut ab = StackFnBuilder::new(Some(&arr_with_name));
        ab.add_param("arr", arr_hint)?;
        ab.add_param("idx", TsTypeHint::Number)?;
        ab.add_param("val", TsTypeHint::Unknown)?;
        ab.set_return_hint(arr_hint);
        let es_cv = ab.capture_parent_local(elem_setter_loc, &elem_setter_name, false, false)?;
        ab.emit_reuse_array_with(
            |b2| {
                b2.emit(Instruction::GetArg(0));
                Ok(())
            },
            |b2| {
                b2.emit(Instruction::GetArg(1));
                Ok(())
            },
            |b2| {
                b2.emit(Instruction::GetVarRef(es_cv));
                b2.emit(Instruction::GetArg(0));
                b2.emit(Instruction::GetArg(1));
                b2.emit(Instruction::GetArrayEl);
                b2.emit(Instruction::GetArg(2));
                b2.emit(Instruction::Call(2));
                Ok(())
            },
        )?;
        ab.emit(Instruction::Return);
        let arr_uf = ab.finish("__pui_tx.ts", self.schemas.clone())?;
        let (arr_fn_name, arr_fn_loc) =
            self.register_fn(arr_with_name, arr_uf, mod_id, span, true)?;

        let pair = self.wrap_updater_along_struct_chain(
            root_ty,
            arr_chain,
            &arr_fn_name,
            arr_fn_loc,
            &[TsTypeHint::Number, TsTypeHint::Unknown],
            mod_id,
            span,
        )?;
        self.array_elem_field_setters.insert(key, pair.clone());
        Ok(pair)
    }

    /// Lift any `TreeUniqueInOut` element updater `(elem, a1..aK) => elem` onto `root.f0...a[idx]`,
    /// producing `(root, idx, a1..aK) => root` (`TreeUniqueInOut`) via `ReuseArrayWith`!
    pub fn wrap_updater_at_array_elem(
        &mut self,
        root_ty: &ModelType,
        arr_chain: &[String],
        elem_fn_name: &str,
        elem_fn_loc: u16,
        elem_extra_hints: &[TsTypeHint],
        mod_id: ModuleId,
        span: Span,
    ) -> Result<(String, u16), String> {
        let key = (root_ty.clone(), arr_chain.to_vec(), elem_fn_name.to_owned());
        if let Some(existing) = self.wrapped_elem_updaters.get(&key) {
            return Ok(existing.clone());
        }
        let arr_ty = self
            .layout
            .resolve_field_chain(root_ty, arr_chain)
            .unwrap_or_else(|| ModelType::Array(Box::new(ModelType::PermissivePlain)));
        let arr_hint = self.layout.ts_hint_for(&arr_ty);

        let uid = self.next_uid;
        self.next_uid += 1;
        let arr_with_name = format!("$ea{uid}");
        let mut ab = StackFnBuilder::new(Some(&arr_with_name));
        ab.add_param("arr", arr_hint)?;
        ab.add_param("idx", TsTypeHint::Number)?;
        for (i, &eh) in elem_extra_hints.iter().enumerate() {
            ab.add_param(&format!("e{i}"), eh)?;
        }
        ab.set_return_hint(arr_hint);
        let es_cv = ab.capture_parent_local(elem_fn_loc, elem_fn_name, false, false)?;
        let extra_len = elem_extra_hints.len();
        ab.emit_reuse_array_with(
            |b2| {
                b2.emit(Instruction::GetArg(0));
                Ok(())
            },
            |b2| {
                b2.emit(Instruction::GetArg(1));
                Ok(())
            },
            |b2| {
                b2.emit(Instruction::GetVarRef(es_cv));
                b2.emit(Instruction::GetArg(0));
                b2.emit(Instruction::GetArg(1));
                b2.emit(Instruction::GetArrayEl);
                for i in 0..extra_len {
                    b2.emit(Instruction::GetArg((2 + i) as u16));
                }
                b2.emit(Instruction::Call((1 + extra_len) as u16));
                Ok(())
            },
        )?;
        ab.emit(Instruction::Return);
        let arr_uf = ab.finish("__pui_tx.ts", self.schemas.clone())?;
        let (arr_fn_name, arr_fn_loc) =
            self.register_fn(arr_with_name, arr_uf, mod_id, span, arr_ty.is_linear_heap())?;

        let mut lifted_hints = Vec::with_capacity(1 + extra_len);
        lifted_hints.push(TsTypeHint::Number);
        lifted_hints.extend_from_slice(elem_extra_hints);
        let pair = self.wrap_updater_along_struct_chain(
            root_ty,
            arr_chain,
            &arr_fn_name,
            arr_fn_loc,
            &lifted_hints,
            mod_id,
            span,
        )?;
        self.wrapped_elem_updaters.insert(key, pair.clone());
        Ok(pair)
    }
}

// ============================================================================
// Main Transaction Lowering Entry Point
// ============================================================================

/// Lower all reachable transactions in `prog` in place into `TreeUniqueInOut` updaters!
pub(crate) fn compile_transactions(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    codecs: &SynthesizedCodecs,
    dirty_slots: &mut DirtyRuntimeSlots,
    linker: &mut ModuleIrLinker,
    links: &BundleModuleLinks,
    strict_mode: bool,
) -> Result<CompiledTransactions, String> {
    // Detach promoted inline `update(target, (d) => ...)` functions from their handler arrows
    // and attach them to `functions[0].constants` (Optimized-only so Reference stays untouched!).
    let inline_sites: Vec<(
        ModuleId,
        crate::engine::compiler::ui::module_graph::InlineUpdateSite,
    )> = prog
        .inline_update_txs
        .iter()
        .map(|(&(m, _, _), &s)| (m, s))
        .collect();
    for (mod_id, site) in inline_sites {
        let tree = &mut prog.modules[mod_id].tree;
        if let Some(slot) = tree.functions[site.owner_fn]
            .constants
            .get_mut(site.const_idx as usize)
        {
            *slot = IrConstant::Primitive(crate::engine::value::PrimitiveValue::Int(0));
        }
        if let Some(op) = tree.functions[site.owner_fn].ops.get_mut(site.make_op_idx) {
            op.op = IrOp::Bytecode(Instruction::Undefined);
        }
        if let Some(parent_link) = tree.functions[site.inline_fn].parent.as_mut() {
            parent_link.function = 0;
        }
        let root_consts = &mut tree.functions[0].constants;
        if !root_consts
            .iter()
            .any(|c| matches!(c, IrConstant::Child(fid) if *fid == site.inline_fn))
        {
            root_consts.push(IrConstant::Child(site.inline_fn));
        }
    }

    let schemas = layout.shared_ts_schemas();
    let mut cache = UpdaterCache::new(layout, schemas.clone(), linker);
    let mut extra_module_closures: BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>> =
        BTreeMap::new();
    let mut txs_meta = Vec::with_capacity(prog.txs.len());
    let mut by_tx_id = BTreeMap::new();
    let mut split_functions = Vec::new();
    let mut plan_audits = Vec::new();

    // First pre-allocate a `bundle_fn` local slot for every compiled transaction function
    // so sub-transaction composition (`subTx(d.sub, ...)`) can reference any sibling `tx`!
    let mut tx_fn_locals = Vec::with_capacity(prog.txs.len());
    for (tx_idx, tx) in prog.txs.iter().enumerate() {
        let cname = format!("__pui_tx_{}_{}", tx.tx_id, sanitize_ident(&tx.local_name));
        let loc =
            cache
                .linker
                .bundle
                .alloc_local(Some(&cname), false, false, TsTypeHint::Unknown)?;
        tx_fn_locals.push((cname, loc));
        by_tx_id.insert(tx.tx_id, tx_idx);
    }

    for tx_idx in 0..prog.txs.len() {
        let tx = prog.txs[tx_idx].clone();
        let summary = &summaries.txs[tx_idx];
        let slice_ty = summary
            .slice_type
            .clone()
            .or_else(|| layout.root_type.clone())
            .unwrap_or(ModelType::PermissivePlain);
        let dom_id = summary.domain_id;
        let (compiled_fn_name, compiled_fn_local) = tx_fn_locals[tx_idx].clone();

        // Classify parameters `1..param_count` (`fx` detection + flat arg shapes)
        let (has_fx_param, user_arg_shapes, flat_arg_slots) =
            classify_tx_parameters(prog, layout, &tx);

        // `Implementation §2.5 & §2.12`: `TxPlan::execution_mode` decides `InPlace` vs `CopyFallback`.
        let is_copy_fallback = !strict_mode
            && summaries
                .tx_plans
                .get(tx_idx)
                .is_some_and(|p| matches!(p.execution_mode, TxExecutionMode::CopyFallback { .. }));
        let shapes_emitted = if is_copy_fallback {
            let raw_name = format!("__pui_tx_raw_{tx_idx}");
            let raw_body_loc = cache.linker.bundle.alloc_local(
                Some(&raw_name),
                false,
                false,
                TsTypeHint::Unknown,
            )?;
            install_tx_export_in_module_root(
                prog,
                &mut extra_module_closures,
                tx.module_id,
                tx.body_fn_id,
                &tx,
                raw_body_loc,
                &raw_name,
            )?;
            let run_copy_loc = links.lookup_framework_export(prog, "__pui_runCopyTx")?;
            let user_arg_count = user_arg_shapes.len();
            let mut wb = StackFnBuilder::new(Some(&compiled_fn_name));
            wb.add_param("slice", TsTypeHint::Unknown)?;
            for ai in 0..user_arg_count {
                wb.add_param(&format!("a{ai}"), TsTypeHint::Unknown)?;
            }
            let res_loc = wb.alloc_local(Some("nextSlice"), false, false, TsTypeHint::Unknown)?;
            let run_cv = wb.capture_parent_local(run_copy_loc, "__pui_runCopyTx", false, false)?;
            let raw_cv = wb.capture_parent_local(raw_body_loc, &raw_name, false, false)?;
            wb.emit(Instruction::GetVarRef(run_cv));
            wb.emit(Instruction::GetArg(0));
            wb.emit(Instruction::GetVarRef(raw_cv));
            for ai in 0..user_arg_count {
                wb.emit(Instruction::GetArg((ai + 1) as u16));
            }
            wb.emit(Instruction::ArrayFrom(user_arg_count as u16));
            wb.emit(Instruction::Call(3));
            wb.emit(Instruction::PutLocal(res_loc));
            // Conservatively mark all dirty bits so views refresh every binding touched by the copy tx
            dirty_slots.emit_mark_all_words_dirty(dirty, &mut wb)?;
            wb.emit(Instruction::GetLocal(res_loc));
            wb.emit(Instruction::Return);
            let copy_fn = wb.finish("__pui_tx.ts", None)?;
            let child_idx = cache.linker.bundle.add_child(copy_fn)?;
            cache.fn_inits.push((compiled_fn_local, child_idx));
            vec!["copy-fallback".to_owned()]
        } else {
            // Emit `TreeUniqueInOut` body in a single forward pass consuming `TxPlan` (`Implementation §2.12`)
            emit_authored_tx_from_plan(
                prog,
                layout,
                summaries,
                dirty,
                codecs,
                dirty_slots,
                &mut cache,
                &mut extra_module_closures,
                &tx_fn_locals,
                tx_idx,
                &slice_ty,
                dom_id,
                &compiled_fn_name,
                strict_mode,
                &mut split_functions,
                &mut plan_audits,
            )?
        };

        if !is_copy_fallback && prog.reachable_txs.contains(&tx_idx) && slice_ty.is_linear_heap() {
            cache
                .obligations
                .push((compiled_fn_name.clone(), tx.module_id, tx.span, true));
        }

        txs_meta.push(CompiledTxMeta {
            tx_idx,
            tx_id: tx.tx_id,
            name: tx.local_name.clone(),
            compiled_fn_name,
            compiled_fn_local,
            domain_id: dom_id,
            slice_type: slice_ty,
            user_arg_shapes,
            flat_arg_slots,
            has_fx_param,
            shapes_emitted,
        });
    }

    // Also specialize `decode<T>(...)` / `pack<T>(...)` / `encode<T>(...)` / `clone<T>(...)` in
    // non-`tx` `App` helper functions (such as `init()` or `migrate()`)!
    let tx_body_fns: std::collections::BTreeSet<(ModuleId, FunctionId)> = prog
        .txs
        .iter()
        .map(|t| (t.module_id, t.body_fn_id))
        .collect();
    let component_fns: std::collections::BTreeSet<(ModuleId, FunctionId)> = prog
        .components
        .iter()
        .map(|c| (c.module_id, c.fn_id))
        .collect();
    let subs_fn_key: Option<(ModuleId, FunctionId)> = prog
        .app
        .as_ref()
        .and_then(|a| a.subscriptions_sym)
        .and_then(|sym| match sym {
            ResolvedSymbol::Helper(hid) => {
                let h = prog.helpers.get(hid)?;
                Some((h.module_id, h.fn_id))
            }
            _ => None,
        });
    for mid in 0..prog.modules.len() {
        if prog.modules[mid].role != ModuleRole::App {
            continue;
        }
        let fn_cnt = prog.modules[mid].tree.functions.len();
        for fid in 0..fn_cnt {
            if tx_body_fns.contains(&(mid, fid)) {
                continue;
            }
            let (p0_slice_ty, is_focus_p0) = prog.modules[mid]
                .tree
                .ui_meta
                .param_types
                .iter()
                .find(|(f, pidx, _)| *f == fid && *pidx == 0)
                .map(|(_, _, p0_ty)| {
                    let (_, wrapper) = unwrap_focus_or_draft(p0_ty);
                    let is_focus = matches!(wrapper, Some("Focus" | "Readonly"));
                    (resolve_type_for_hint(prog, layout, mid, p0_ty), is_focus)
                })
                .unwrap_or((None, false));
            rewrite_codec_intrinsics_in_fn(
                prog,
                layout,
                codecs,
                &mut extra_module_closures,
                mid,
                fid,
                p0_slice_ty.as_ref(),
            )?;
            if is_focus_p0
                && fid != 0
                && !component_fns.contains(&(mid, fid))
                && subs_fn_key != Some((mid, fid))
                && let Some(ref slice_ty) = p0_slice_ty
            {
                decouple_focus_helper_child_closures_from_param0(prog, layout, mid, fid, slice_ty)?;
            }
        }
    }

    // Lower `DraftArray` methods (`.swap`, `.removeAt`, `.sortBy`, etc.) inside ANY reachable `App`
    // helper that uses them (safe for non-arrays thanks to `Array.isArray(a)` guard), and lower
    // synchronous `subTx(...)` calls inside `App` helpers transitively called from `tx(...)` bodies!
    let helper_count = prog.helpers.len();
    for hid in 0..helper_count {
        if !prog.reachable_helpers.contains(&hid) {
            continue;
        }
        let h = prog.helpers[hid].clone();
        if h.role != ModuleRole::App || tx_body_fns.contains(&(h.module_id, h.fn_id)) {
            continue;
        }
        let hs = summaries.helpers.get(hid);
        if hs.is_some_and(|s| s.uses_draft_array_methods) {
            rewrite_draft_array_methods_in_fn(
                prog,
                &mut cache,
                &mut extra_module_closures,
                h.module_id,
                h.fn_id,
                h.span,
            )?;
        }
        if summaries.tx_called_helpers.contains(&hid)
            && hs.is_some_and(|s| !s.calls_sub_tx.is_empty())
        {
            rewrite_sub_tx_calls_in_helper_fn(
                prog,
                &mut extra_module_closures,
                &tx_fn_locals,
                h.module_id,
                h.fn_id,
            )?;
        }
    }

    let _ = links;
    Ok(CompiledTransactions {
        txs: txs_meta,
        by_tx_id,
        fn_inits: cache.fn_inits,
        extra_module_closures,
        split_functions,
        ownership_obligations: cache.obligations,
        plan_audits,
    })
}

pub(crate) fn tx_has_fx_param(
    prog: &LinkedProgram,
    tx: &crate::engine::compiler::ui::module_graph::LinkedTx,
) -> bool {
    let tree = &prog.modules[tx.module_id].tree;
    let func = &tree.functions[tx.body_fn_id];
    let total_params = func.parameters.len();
    if total_params <= 1 {
        return false;
    }
    let last_idx = (total_params - 1) as u16;
    let typed_fx = tree.ui_meta.param_types.iter().any(|(fid, pidx, ty)| {
        *fid == tx.body_fn_id
            && *pidx == last_idx
            && matches!(ty, UiTypeExpr::Ref { name, .. } if name == "Fx")
    });
    let named_fx = func
        .parameters
        .get(last_idx as usize)
        .and_then(|n| *n)
        .is_some_and(|nid| tree.names.name(nid) == "fx");
    typed_fx || named_fx
}

fn classify_tx_parameters(
    prog: &LinkedProgram,
    _layout: &ModelLayout,
    tx: &crate::engine::compiler::ui::module_graph::LinkedTx,
) -> (bool, Vec<Option<FlatArgShape>>, usize) {
    let tree = &prog.modules[tx.module_id].tree;
    let func = &tree.functions[tx.body_fn_id];
    let total_params = func.parameters.len();
    if total_params <= 1 {
        return (false, Vec::new(), 0);
    }
    let has_fx = tx_has_fx_param(prog, tx);

    let user_end = if has_fx {
        total_params - 1
    } else {
        total_params
    };
    let mut shapes = Vec::with_capacity(user_end.saturating_sub(1));
    let mut flat_slots = 0usize;
    for pidx in 1..user_end {
        let ty_opt = tree
            .ui_meta
            .param_types
            .iter()
            .find(|(fid, pi, _)| *fid == tx.body_fn_id && usize::from(*pi) == pidx)
            .map(|(_, _, ty)| ty);
        if let Some(ty_expr) = ty_opt
            && let TxArgClassification::Flat(shape) =
                classify_tx_arg_type(prog, tx.module_id, ty_expr, &BTreeMap::new())
        {
            flat_slots += match &shape {
                FlatArgShape::Scalar(_) => 1,
                FlatArgShape::FlatRecord(fs) => fs.len(),
                FlatArgShape::ResultRecord { ok_fields, .. } => 1 + ok_fields.len() + 1,
            };
            shapes.push(Some(shape));
        } else {
            flat_slots += 1;
            shapes.push(None);
        }
    }
    (has_fx, shapes, flat_slots)
}

/// Ensure a synthetic closure variable on `(mod_id, fn_id)` points to `bundle_local` on `bundle_fn`!
pub(crate) fn bind_bundle_local_in_module_fn(
    prog: &mut LinkedProgram,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    bundle_local: u16,
    debug_name: &str,
) -> Result<u16, String> {
    let entries = extra_closures.entry(mod_id).or_default();
    let root_cv = if let Some(&(existing_cv, _)) = entries.iter().find(|(_, t)| {
        matches!(
            t,
            ModuleClosureTarget::BundleLocal { local, .. } if *local == bundle_local
        )
    }) {
        existing_cv
    } else {
        let tree = &mut prog.modules[mod_id].tree;
        let name_c = ensure_ir_string_const(
            &mut tree.functions[0],
            JsString::try_from_utf8(debug_name).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let cv = u16::try_from(tree.functions[0].closure_variables.len())
            .map_err(|_| "module root closure overflow".to_owned())?;
        tree.functions[0].closure_variables.push(ClosureVariable {
            source: ClosureSource::ModuleImport,
            name: ClosureVariableName::Constant(name_c),
            is_lexical: false,
            is_const: false,
            kind: ClosureVariableKind::Normal,
        });
        entries.push((
            cv,
            ModuleClosureTarget::BundleLocal {
                local: bundle_local,
                is_lexical: false,
            },
        ));
        cv
    };

    ensure_closure_relay_from_module_root(
        &mut prog.modules[mod_id].tree,
        fn_id,
        root_cv,
        debug_name,
    )
    .map_err(|e| e.to_string())
}

fn alloc_ir_temp_local(func: &mut FunctionIr) -> Result<u16, String> {
    let idx = u16::try_from(func.locals.len()).map_err(|_| "too many IR locals".to_owned())?;
    let placeholder = func
        .function_name
        .or_else(|| func.locals.first().copied())
        .or_else(|| func.parameter_names.first().copied())
        .ok_or_else(|| "missing NameId on FunctionIr".to_owned())?;
    func.locals.push(placeholder);
    Ok(idx)
}

fn append_dirty_mask_or_ir(
    prog: &mut LinkedProgram,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    dirty_slots: &DirtyRuntimeSlots,
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    mask: &DirtyMask,
    out: &mut Vec<SpannedIrOp>,
) -> Result<(), String> {
    let Some(words) = dirty_slots.domain_words.get(dom_id) else {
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
        let cv =
            bind_bundle_local_in_module_fn(prog, extra_closures, mod_id, fn_id, w_loc, &wname)?;
        out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(cv)),
            pc_site: None,
        });
        out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PushI32(bits as i32)),
            pc_site: None,
        });
        out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::BitOr),
            pc_site: None,
        });
        out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutVarRef(cv)),
            pc_site: None,
        });
    }
    Ok(())
}

/// Emit `prog.modules[tx.module_id].tree.functions[tx.body_fn_id]` into a `TreeUniqueInOut`
/// function `(d, ...args) => updated_d` in a single forward pass consuming `TxPlan`
/// (`Implementation §2.12`) and export it to `compiled_fn_local`.
fn emit_authored_tx_from_plan(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    codecs: &SynthesizedCodecs,
    dirty_slots: &mut DirtyRuntimeSlots,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    tx_fn_locals: &[(String, u16)],
    tx_idx: usize,
    slice_ty: &ModelType,
    dom_id: DomainId,
    compiled_fn_name: &str,
    strict_mode: bool,
    split_functions: &mut Vec<SplitFunctionRecord>,
    plan_audits: &mut Vec<TxPlanEmissionAudit>,
) -> Result<Vec<String>, String> {
    let tx = prog.txs[tx_idx].clone();
    let mod_id = tx.module_id;
    let fn_id = tx.body_fn_id;
    let mut shapes_emitted: Vec<String> = Vec::new();

    // Set function debug name & return type hint (`ts_param_hints[0]` was already set by `model.rs`)
    {
        let tree = &mut prog.modules[mod_id].tree;
        let name_id = tree.names.intern(compiled_fn_name);
        tree.functions[fn_id].function_name = Some(name_id);
        let hint = layout.ts_hint_for(slice_ty);
        tree.functions[fn_id].ts_param_hints[0] = hint;
        tree.functions[fn_id].ts_return_hint = hint;
    }

    // Step 1: Forward-pass normalizations (inline `perceus-ui/nav` read helpers, linear slice aliases,
    // `for...of` over linear arrays, decouple `fx.request` callbacks, and specialize codec intrinsics)
    let pre_norm_ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    inline_nav_read_helpers_in_fn(prog, mod_id, fn_id)?;
    let mut inlined_any_alias =
        inline_linear_slice_local_aliases(prog, layout, mod_id, fn_id, slice_ty)?;
    let lowered_for_of = lower_for_of_model_arrays_in_fn(prog, layout, mod_id, fn_id, slice_ty)?;
    if lowered_for_of {
        inlined_any_alias |=
            inline_linear_slice_local_aliases(prog, layout, mod_id, fn_id, slice_ty)?;
    }
    decouple_tx_fx_callbacks_from_param0(
        prog,
        extra_closures,
        cache.linker,
        &mut cache.next_uid,
        mod_id,
        fn_id,
    )?;
    rewrite_codec_intrinsics_in_fn(
        prog,
        layout,
        codecs,
        extra_closures,
        mod_id,
        fn_id,
        Some(slice_ty),
    )?;
    let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    let step1_shifted_ops = lowered_for_of || inlined_any_alias || ops_len != pre_norm_ops_len;

    // Step 2: Single forward pass over `orig_ops` driven strictly by `TxPlan::write_sites`
    // and parser-marked `op_range`s (`Implementation §2.12`) into a fresh `ForwardIrBuilder`.
    let tx_plan_opt = summaries.tx_plans.get(tx_idx);
    let mut has_uncovered_mutations = summaries
        .txs
        .get(tx_idx)
        .is_some_and(|s| s.has_uncovered_calls);

    // Index `TxPlan::write_sites` by category & parser `op_range.start` so the forward emitter
    // only dispatches emitters at sites planned by `TxPlan`!
    let mut plan_has_nav = false;
    let mut plan_has_sub_tx = false;
    let mut plan_has_buffer = false;
    let mut plan_has_draft = false;
    let mut nav_starts: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut sub_tx_starts: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut buffer_starts: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut draft_starts: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut nav_any_unranged = false;
    let mut sub_tx_any_unranged = false;
    let mut buffer_any_unranged = false;
    let mut draft_any_unranged = false;
    if let Some(plan) = tx_plan_opt {
        for site in &plan.write_sites {
            match &site.kind {
                TxWriteKind::NavHelperCall { .. } => {
                    plan_has_nav = true;
                    if let Some(r) = &site.op_range {
                        nav_starts.insert(r.start);
                    } else {
                        nav_any_unranged = true;
                    }
                }
                TxWriteKind::SubTxCall { .. } => {
                    plan_has_sub_tx = true;
                    if let Some(r) = &site.op_range {
                        sub_tx_starts.insert(r.start);
                    } else {
                        sub_tx_any_unranged = true;
                    }
                }
                TxWriteKind::BufferWrite {
                    via_helper: false, ..
                } => {
                    plan_has_buffer = true;
                    if let Some(r) = &site.op_range {
                        buffer_starts.insert(r.start);
                    } else {
                        buffer_any_unranged = true;
                    }
                }
                TxWriteKind::FieldWrite { .. }
                | TxWriteKind::NestedFieldWrite { .. }
                | TxWriteKind::ArrayLengthWrite { .. }
                | TxWriteKind::ArrayIndexWrite { .. }
                | TxWriteKind::ArrayMethod { .. } => {
                    plan_has_draft = true;
                    if let Some(r) = &site.op_range {
                        draft_starts.insert(r.start);
                    } else {
                        draft_any_unranged = true;
                    }
                }
                _ => {}
            }
        }
    }

    let unconditional_mask = dirty
        .tx_unconditional_masks
        .get(tx_idx)
        .cloned()
        .unwrap_or_default();
    let all_writes = tx_plan_opt
        .map(|p| {
            let (u, c, _) = p.derive_write_sets();
            let mut merged = u;
            merged.extend(c);
            merged
        })
        .or_else(|| {
            summaries
                .txs
                .get(tx_idx)
                .map(crate::engine::compiler::ui::summary::TxWriteSummary::all_writes)
        })
        .unwrap_or_default();
    let has_whole_container_array_write = all_writes.iter().any(
        |w| matches!(w, ModelPath::Field(p) if field_path_contains_array(layout, slice_ty, p)),
    );
    let whole_container_elem_masks: Vec<(DomainId, DirtyMask)> = if has_whole_container_array_write
    {
        dirty
            .tx_elem_domain_masks
            .get(tx_idx)
            .map(|v| v.iter().filter(|(_, m)| !m.is_zero()).cloned().collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Precompute source byte offsets for `orig_ops` (immutable during the forward pass)
    let orig_op_meta: Vec<(usize, bool)> = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let mut cur_pc = func.source.span.start.byte_offset;
        func.ops
            .iter()
            .map(|sop| {
                if let Some(s) = sop.pc_site {
                    cur_pc = s.as_usize();
                }
                let is_write = matches!(
                    sop.op,
                    IrOp::Bytecode(
                        Instruction::PutField(_)
                            | Instruction::PutArrayEl
                            | Instruction::Call(_)
                            | Instruction::CallMethod(_)
                    )
                );
                (cur_pc, is_write)
            })
            .collect()
    };
    let mut tx_matched_rewrites: Vec<(usize, &'static str)> = Vec::new();
    let record_emitted_site =
        |matched: &mut Vec<(usize, &'static str)>, start: usize, end: usize, tag: &'static str| {
            let pc = orig_op_meta[start..end]
                .iter()
                .rev()
                .find(|(_, is_w)| *is_w)
                .or_else(|| orig_op_meta.get(start))
                .map_or(0, |(p, _)| *p);
            matched.push((pc, tag));
        };

    let mut fb = ForwardIrBuilder::new(ops_len);
    let mut cursor = 0usize;
    while cursor < ops_len {
        // 2a. Rewrite `Undefined; Return` -> `[unconditional dirty epilogue]; GetArg(0); Return`
        let is_undef_return = {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            cursor + 1 < ops_len
                && matches!(ops[cursor].op, IrOp::Bytecode(Instruction::Undefined))
                && matches!(ops[cursor + 1].op, IrOp::Bytecode(Instruction::Return))
        };
        if is_undef_return {
            let mut epilogue = Vec::new();
            if !unconditional_mask.is_zero() {
                append_dirty_mask_or_ir(
                    prog,
                    extra_closures,
                    dirty_slots,
                    mod_id,
                    fn_id,
                    dom_id,
                    &unconditional_mask,
                    &mut epilogue,
                )?;
            }
            for (edom_id, edom_mask) in &whole_container_elem_masks {
                append_dirty_mask_or_ir(
                    prog,
                    extra_closures,
                    dirty_slots,
                    mod_id,
                    fn_id,
                    *edom_id,
                    edom_mask,
                    &mut epilogue,
                )?;
            }
            let pc_site = prog.modules[mod_id].tree.functions[fn_id].ops[cursor].pc_site;
            epilogue.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site,
            });
            let ret_op =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor + 1]);
            epilogue.push(ret_op);
            fb.emit_replacement(cursor..(cursor + 2), epilogue)
                .map_err(|e| e.to_string())?;
            cursor += 2;
            continue;
        }

        // 2a-bis. Planned `NavHelperCall` (`push(d.nav, r)`, `pop(d.nav)`, `replace(d.nav, r)`, `resetTo(d.nav, r)`)
        if plan_has_nav
            && (step1_shifted_ops || nav_any_unranged || nav_starts.contains(&cursor))
            && let Some((stmt_end, rep)) = try_rewrite_nav_tx_mutation_at(
                prog,
                layout,
                dirty,
                dirty_slots,
                cache,
                extra_closures,
                mod_id,
                fn_id,
                dom_id,
                slice_ty,
                cursor,
                &mut shapes_emitted,
            )?
        {
            record_emitted_site(&mut tx_matched_rewrites, cursor, stmt_end, "nav");
            fb.emit_replacement(cursor..stmt_end, rep)
                .map_err(|e| e.to_string())?;
            cursor = stmt_end;
            continue;
        }

        // 2b. Planned `SubTxCall` composition: `GetVarRef(sub_tx_cv); GetArg(0); ...; Call(argc); Drop`
        if plan_has_sub_tx
            && (step1_shifted_ops || sub_tx_any_unranged || sub_tx_starts.contains(&cursor))
            && let Some((stmt_end, rep)) = try_rewrite_sub_tx_call_at(
                prog,
                layout,
                summaries,
                dirty,
                dirty_slots,
                cache,
                extra_closures,
                tx_fn_locals,
                mod_id,
                fn_id,
                dom_id,
                slice_ty,
                cursor,
                &mut shapes_emitted,
            )?
        {
            record_emitted_site(&mut tx_matched_rewrites, cursor, stmt_end, "sub_tx");
            fb.emit_replacement(cursor..stmt_end, rep)
                .map_err(|e| e.to_string())?;
            cursor = stmt_end;
            continue;
        }

        // 2c. Planned `BufferWrite`: keep native `PutArrayEl`, set buffer dirty bit
        if plan_has_buffer
            && (step1_shifted_ops || buffer_any_unranged || buffer_starts.contains(&cursor))
            && let Some((stmt_end, rep)) = try_instrument_buffer_write_at(
                prog,
                dirty,
                dirty_slots,
                extra_closures,
                mod_id,
                fn_id,
                dom_id,
                cursor,
            )?
        {
            record_emitted_site(&mut tx_matched_rewrites, cursor, stmt_end, "buffer");
            fb.emit_replacement(cursor..stmt_end, rep)
                .map_err(|e| e.to_string())?;
            cursor = stmt_end;
            continue;
        }

        // 2d. Planned draft mutation (`FieldWrite`, `NestedFieldWrite`, `ArrayLengthWrite`, `ArrayIndexWrite`, `ArrayMethod`)
        if plan_has_draft
            && (step1_shifted_ops || draft_any_unranged || draft_starts.contains(&cursor))
            && matches!(
                prog.modules[mod_id].tree.functions[fn_id].ops[cursor].op,
                IrOp::Bytecode(Instruction::GetArg(0))
            )
            && let Some((stmt_end, rep)) = try_rewrite_draft_mutation_at(
                prog,
                layout,
                dirty,
                codecs,
                dirty_slots,
                cache,
                extra_closures,
                mod_id,
                fn_id,
                dom_id,
                slice_ty,
                cursor,
                &mut shapes_emitted,
            )?
        {
            record_emitted_site(&mut tx_matched_rewrites, cursor, stmt_end, "draft_mutation");
            fb.emit_replacement(cursor..stmt_end, rep)
                .map_err(|e| e.to_string())?;
            cursor = stmt_end;
            continue;
        }

        // Soundness check: detect any mutation op copied verbatim without direct lowering
        // (e.g. local alias write, 2D nested array write, unrewritten mutating array method, or helper call).
        {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            match func.ops[cursor].op {
                IrOp::Bytecode(
                    Instruction::PutField(_) | Instruction::PutArrayEl | Instruction::Delete,
                ) => {
                    has_uncovered_mutations = true;
                }
                IrOp::Bytecode(Instruction::GetField2(kc)) => {
                    if let Some(mname) = ir_const_string(func, kc)
                        && matches!(
                            mname.as_str(),
                            "push"
                                | "pop"
                                | "shift"
                                | "unshift"
                                | "splice"
                                | "sort"
                                | "reverse"
                                | "fill"
                                | "copyWithin"
                                | "clear"
                                | "truncate"
                                | "insert"
                                | "removeAt"
                                | "removeWhere"
                                | "swap"
                                | "move"
                                | "set"
                                | "sortBy"
                        )
                    {
                        has_uncovered_mutations = true;
                    }
                }
                IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                    match prog.resolve_fn_closure_symbol(mod_id, fn_id, cv) {
                        Some(ResolvedSymbol::Tx(_)) => {
                            has_uncovered_mutations = true;
                        }
                        Some(ResolvedSymbol::Helper(hid))
                            if prog.helpers[hid].role == ModuleRole::Framework
                                && matches!(
                                    prog.helpers[hid].local_name.as_str(),
                                    "push" | "pop" | "replace" | "resetTo"
                                ) =>
                        {
                            has_uncovered_mutations = true;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        let op_copy = clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
        fb.copy_op(cursor, op_copy);
        cursor += 1;
    }

    fb.finish(&mut prog.modules[mod_id].tree.functions[fn_id])
        .map_err(|e| e.to_string())?;

    // Fallback lowering for any remaining unrewritten `DraftArray` methods (e.g. on local aliases
    // or 2D nested arrays) and unrewritten synchronous `subTx(...)` calls inside this `tx` body.
    if rewrite_draft_array_methods_in_fn(prog, cache, extra_closures, mod_id, fn_id, tx.span)? {
        has_uncovered_mutations = true;
    }
    if rewrite_sub_tx_calls_in_helper_fn(prog, extra_closures, tx_fn_locals, mod_id, fn_id)? {
        has_uncovered_mutations = true;
    }

    // Verify `TxPlan::write_sites` agreement with emitted write sites (`Implementation §2.12`)
    if let Some(plan) = tx_plan_opt {
        let mut remaining_tx: Vec<(usize, &'static str)> = tx_matched_rewrites;
        let mut matched_count = 0usize;
        let mut plan_only = Vec::new();
        for site in &plan.write_sites {
            if !site.kind.expects_direct_tx_rewrite() {
                continue;
            }
            if let Some(pos) = remaining_tx.iter().position(|(pc, _)| *pc == site.pc_off) {
                remaining_tx.remove(pos);
                matched_count += 1;
            } else {
                plan_only.push((site.pc_off, format!("{:?}", site.kind)));
            }
        }
        let emitted_only: Vec<(usize, String)> = remaining_tx
            .into_iter()
            .map(|(pc, tag)| (pc, tag.to_owned()))
            .collect();
        plan_audits.push(TxPlanEmissionAudit {
            tx_id: tx_idx,
            tx_name: plan.name.clone(),
            matched_count,
            plan_only,
            emitted_only,
        });
    }

    // Step 3 (only when uncovered helper/alias/2D mutations occurred): prepend conservative
    // `tx_all_masks`, element-domain masks, and `<For>` overflow notifications before each
    // `GetArg(0); Return` in a single forward pass.
    if has_uncovered_mutations {
        let ret_mask = dirty.tx_all_masks.get(tx_idx).cloned().unwrap_or_default();
        let emit_elem_masks: Vec<(DomainId, DirtyMask)> = dirty
            .tx_elem_domain_masks
            .get(tx_idx)
            .map(|v| v.iter().filter(|(_, m)| !m.is_zero()).cloned().collect())
            .unwrap_or_default();
        let mut overflow_arr_chains: Vec<Vec<String>> = Vec::new();
        if dom_id == 0 {
            let mut seen = std::collections::BTreeSet::new();
            for wp in &all_writes {
                collect_root_array_chains_for_write(layout, slice_ty, wp, &mut seen);
            }
            overflow_arr_chains = seen.into_iter().collect();
        }
        if !ret_mask.is_zero() || !emit_elem_masks.is_empty() || !overflow_arr_chains.is_empty() {
            let post_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
            let mut ep_fb = ForwardIrBuilder::new(post_len);
            let mut idx = 0usize;
            while idx < post_len {
                let is_ret_arg0 = idx + 1 < post_len
                    && matches!(
                        prog.modules[mod_id].tree.functions[fn_id].ops[idx].op,
                        IrOp::Bytecode(Instruction::GetArg(0))
                    )
                    && matches!(
                        prog.modules[mod_id].tree.functions[fn_id].ops[idx + 1].op,
                        IrOp::Bytecode(Instruction::Return)
                    );
                if is_ret_arg0 {
                    let mut patch = Vec::new();
                    if !ret_mask.is_zero() {
                        append_dirty_mask_or_ir(
                            prog,
                            extra_closures,
                            dirty_slots,
                            mod_id,
                            fn_id,
                            dom_id,
                            &ret_mask,
                            &mut patch,
                        )?;
                    }
                    for (edom_id, edom_mask) in &emit_elem_masks {
                        append_dirty_mask_or_ir(
                            prog,
                            extra_closures,
                            dirty_slots,
                            mod_id,
                            fn_id,
                            *edom_id,
                            edom_mask,
                            &mut patch,
                        )?;
                    }
                    for arr_chain in &overflow_arr_chains {
                        let (_, regs_loc) =
                            dirty_slots.ensure_array_path_regions(arr_chain, cache.linker)?;
                        let notify_cv = bind_bundle_local_in_module_fn(
                            prog,
                            extra_closures,
                            mod_id,
                            fn_id,
                            dirty_slots.notify_dirty_row_local,
                            "__pui_notify_dirty_row",
                        )?;
                        let regs_cv = bind_bundle_local_in_module_fn(
                            prog,
                            extra_closures,
                            mod_id,
                            fn_id,
                            regs_loc,
                            "__pui_arr_regs",
                        )?;
                        patch.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetVarRef(notify_cv)),
                            pc_site: None,
                        });
                        patch.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetVarRef(regs_cv)),
                            pc_site: None,
                        });
                        patch.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::PushI32(-1)),
                            pc_site: None,
                        });
                        patch.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Call(2)),
                            pc_site: None,
                        });
                        patch.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Drop),
                            pc_site: None,
                        });
                    }
                    ep_fb
                        .emit_insert_before(idx, patch, true)
                        .map_err(|e| e.to_string())?;
                }
                let op_copy =
                    clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[idx]);
                ep_fb.copy_op(idx, op_copy);
                idx += 1;
            }
            ep_fb
                .finish(&mut prog.modules[mod_id].tree.functions[fn_id])
                .map_err(|e| e.to_string())?;
        }
    }

    // Step 3.5 (`C3`): Auto-split oversized sequential multi-statement transactions (`> 600` ops or `> 255` regs)
    // at safe top-level statement boundaries into `TreeUniqueInOut` parts before enforcing `PUI802`!
    {
        let (bc_pre, reg_pre) = {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            let bc = func
                .ops
                .iter()
                .filter(|s| matches!(s.op, IrOp::Bytecode(_) | IrOp::PushConstant(_)))
                .count();
            (bc, func.parameters.len() + func.locals.len())
        };
        if bc_pre > 600 || reg_pre > 255 {
            try_auto_split_oversized_tx(
                prog,
                cache,
                extra_closures,
                mod_id,
                fn_id,
                tx_idx,
                &tx,
                slice_ty,
                compiled_fn_name,
                bc_pre,
                reg_pre,
                split_functions,
            )?;
        }
    }

    // Step 4: Check `PUI802` budget (`<= 600` bytecode ops and `<= 255` locals)
    {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let bc_count = func
            .ops
            .iter()
            .filter(|s| matches!(s.op, IrOp::Bytecode(_) | IrOp::PushConstant(_)))
            .count();
        let reg_est = func.parameters.len() + func.locals.len();
        if bc_count > 600 || reg_est > 255 {
            let sp = prog.span_of(mod_id, tx.span);
            prog.diagnostics.push(UiDiagnostic::for_code(
                "PUI802",
                strict_mode,
                sp,
                format!(
                    "Transaction `{}` exceeds single-function Perceus budget ({bc_count} ops, {reg_est} locals; limits are 600 ops / 255 registers).",
                    tx.local_name
                ),
                "Split large sequential updates into smaller `tx(...)` functions composed inside a parent transaction.",
            ));
        }
    }

    // Step 5: Export `MakeClosure(body_fn_const)` into `compiled_fn_local` AND call `__pui_setCompiledTxId(txVar, tx.tx_id, tx.local_name)`
    // at the end of `prog.modules[mod_id].tree.functions[0]`!
    install_tx_export_in_module_root(
        prog,
        extra_closures,
        mod_id,
        fn_id,
        &tx,
        tx_fn_locals[tx_idx].1,
        compiled_fn_name,
    )?;

    if shapes_emitted.is_empty() {
        shapes_emitted.push("noop-unique".to_owned());
    }
    Ok(shapes_emitted)
}

fn type_contains_array(
    layout: &ModelLayout,
    ty: &ModelType,
    visited: &mut std::collections::BTreeSet<crate::engine::compiler::ui::model::ModelStructId>,
) -> bool {
    match ty {
        ModelType::Array(_) => true,
        ModelType::Nullable(inner) => type_contains_array(layout, inner, visited),
        ModelType::Struct(sid) => {
            if !visited.insert(*sid) {
                return false;
            }
            layout.structs.get(*sid).is_some_and(|st| {
                st.fields
                    .iter()
                    .any(|f| type_contains_array(layout, &f.ty, visited))
            })
        }
        ModelType::DiscriminatedUnion { variants, .. } => variants
            .iter()
            .any(|(_, sid)| type_contains_array(layout, &ModelType::Struct(*sid), visited)),
        _ => false,
    }
}

fn field_path_contains_array(layout: &ModelLayout, root_ty: &ModelType, path: &[String]) -> bool {
    let mut cur = root_ty.clone();
    for seg in path {
        let Some(next) = layout.resolve_single_field(&cur, seg) else {
            return false;
        };
        if matches!(next, ModelType::Array(_)) {
            return true;
        }
        cur = next;
    }
    let mut visited = std::collections::BTreeSet::new();
    type_contains_array(layout, &cur, &mut visited)
}

fn collect_descendant_root_array_chains(
    layout: &ModelLayout,
    ty: &ModelType,
    prefix: &mut Vec<String>,
    visited: &mut std::collections::BTreeSet<crate::engine::compiler::ui::model::ModelStructId>,
    out: &mut std::collections::BTreeSet<Vec<String>>,
) {
    match ty {
        ModelType::Array(_) => {
            if !prefix.is_empty() {
                out.insert(prefix.clone());
            }
        }
        ModelType::Nullable(inner) => {
            collect_descendant_root_array_chains(layout, inner, prefix, visited, out);
        }
        ModelType::Struct(sid) => {
            if !visited.insert(*sid) {
                return;
            }
            if let Some(st) = layout.structs.get(*sid) {
                for f in &st.fields {
                    prefix.push(f.name.clone());
                    collect_descendant_root_array_chains(layout, &f.ty, prefix, visited, out);
                    prefix.pop();
                }
            }
        }
        ModelType::DiscriminatedUnion { variants, .. } => {
            for (_, sid) in variants {
                collect_descendant_root_array_chains(
                    layout,
                    &ModelType::Struct(*sid),
                    prefix,
                    visited,
                    out,
                );
            }
        }
        _ => {}
    }
}

fn collect_root_array_chains_for_write(
    layout: &ModelLayout,
    root_ty: &ModelType,
    wp: &ModelPath,
    out: &mut std::collections::BTreeSet<Vec<String>>,
) {
    let path = match wp {
        ModelPath::ArrayElements(p) | ModelPath::Field(p) => p,
        ModelPath::ArrayStructure(_) | ModelPath::Buffer(_) => return,
    };
    let mut cur = root_ty.clone();
    let mut prefix = Vec::new();
    for seg in path {
        let Some(next) = layout.resolve_single_field(&cur, seg) else {
            return;
        };
        prefix.push(seg.clone());
        if matches!(next, ModelType::Array(_)) {
            out.insert(prefix.clone());
            return;
        }
        cur = next;
    }
    let mut visited = std::collections::BTreeSet::new();
    collect_descendant_root_array_chains(layout, &cur, &mut prefix, &mut visited, out);
}

fn ir_op_stack_effect(op: &IrOp) -> Option<(i32, i32)> {
    match op {
        IrOp::PushConstant(_) | IrOp::MakeClosure(_) | IrOp::ImportMeta { .. } | IrOp::UiJsx(_) => {
            Some((0, 1))
        }
        IrOp::GlobalSet(_) | IrOp::CapturedLexicalSet(_) => Some((1, 1)),
        IrOp::EnterScope(_)
        | IrOp::PrepareCatchScope(_)
        | IrOp::LeaveScope(_)
        | IrOp::ParameterInitializationEnd
        | IrOp::UiMark(_) => Some((0, 0)),
        IrOp::Bytecode(insn) => {
            let (pops, pushes, _) = insn_stack_effect(insn)?;
            Some((pops, pushes))
        }
        _ => None,
    }
}

/// Rewrite any `DraftArray`-only method call (`clear`, `truncate`, `insert`, `removeAt`,
/// `removeWhere`, `swap`, `move`, `set`) in `(mod_id, fn_id)` from `GetField2(op); <args>; CallMethod(argc)`
/// into `GetVarRef(__pui_draft_<op>); Swap; <args>; Call(argc + 1)`.
fn rewrite_draft_array_methods_in_fn(
    prog: &mut LinkedProgram,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    span: Span,
) -> Result<bool, String> {
    let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    let mut matches: Vec<(usize, String, usize, u16)> = Vec::new();
    {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        for cursor in 0..ops_len {
            if let IrOp::Bytecode(Instruction::GetField2(kc)) = func.ops[cursor].op
                && let Some(op_name) = ir_const_string(func, kc)
                && matches!(
                    op_name.as_str(),
                    "clear"
                        | "truncate"
                        | "insert"
                        | "removeAt"
                        | "removeWhere"
                        | "swap"
                        | "move"
                        | "set"
                        | "sortBy"
                )
            {
                let mut depth: i32 = 0;
                for i in (cursor + 1)..ops_len {
                    if let IrOp::Bytecode(Instruction::CallMethod(argc)) = func.ops[i].op
                        && depth == i32::from(argc)
                    {
                        matches.push((cursor, op_name, i, argc));
                        break;
                    }
                    let Some((pops, pushes)) = ir_op_stack_effect(&func.ops[i].op) else {
                        break;
                    };
                    if depth < pops {
                        break;
                    }
                    depth = depth - pops + pushes;
                }
            }
        }
    }
    if matches.is_empty() {
        return Ok(false);
    }

    let mut per_pc: BTreeMap<usize, Vec<SpannedIrOp>> = BTreeMap::new();
    for (cursor, op_name, call_pos, argc) in matches {
        let (hname, hloc) = cache.ensure_in_place_draft_array_helper(&op_name, mod_id, span)?;
        let hcv =
            bind_bundle_local_in_module_fn(prog, extra_closures, mod_id, fn_id, hloc, &hname)?;
        per_pc.insert(
            cursor,
            vec![
                SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(hcv)),
                    pc_site: None,
                },
                SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Swap),
                    pc_site: None,
                },
            ],
        );
        per_pc.insert(
            call_pos,
            vec![SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(argc + 1)),
                pc_site: None,
            }],
        );
    }

    let mut fb = ForwardIrBuilder::new(ops_len);
    for idx in 0..ops_len {
        if let Some(rep) = per_pc.remove(&idx) {
            fb.emit_replacement(idx..(idx + 1), rep)
                .map_err(|e| e.to_string())?;
        } else {
            let op_copy = clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[idx]);
            fb.copy_op(idx, op_copy);
        }
    }
    fb.finish(&mut prog.modules[mod_id].tree.functions[fn_id])
        .map_err(|e| e.to_string())
}

/// Rewrite synchronous `subTx(sliceExpr, ...args)` calls inside `Draft` helpers (or unrewritten
/// alias calls in `tx` bodies) into direct calls to the compiled `TreeUniqueInOut` transaction
/// function, writing the returned updated slice back into `obj.field`, `arr[idx]`, or local/arg!
fn rewrite_sub_tx_calls_in_helper_fn(
    prog: &mut LinkedProgram,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    tx_fn_locals: &[(String, u16)],
    mod_id: ModuleId,
    fn_id: FunctionId,
) -> Result<bool, String> {
    let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    let mut fb = ForwardIrBuilder::new(ops_len);
    let mut cursor = 0usize;
    while cursor < ops_len {
        let matched = {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            if let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                func.ops[cursor].op
                && let Some(ResolvedSymbol::Tx(sub_tid)) =
                    prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
            {
                // Find the matching `Call(argc)` where `argc >= 1`
                let mut depth: i32 = 0;
                let mut found = None;
                for i in (cursor + 1)..ops_len {
                    if let IrOp::Bytecode(Instruction::Call(argc)) = func.ops[i].op
                        && argc >= 1
                        && depth == i32::from(argc)
                    {
                        if let Some(arg_ranges) =
                            split_balanced_arg_slices(&func.ops, (cursor + 1)..i, usize::from(argc))
                        {
                            found = Some((sub_tid, i, arg_ranges));
                        }
                        break;
                    }
                    let Some((pops, pushes)) = ir_op_stack_effect(&func.ops[i].op) else {
                        break;
                    };
                    if depth < pops {
                        break;
                    }
                    depth = depth - pops + pushes;
                }
                found
            } else {
                None
            }
        };

        let Some((sub_tid, call_pos, arg_ranges)) = matched else {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fb.copy_op(cursor, op_copy);
            cursor += 1;
            continue;
        };

        let Some((sub_tx_name, sub_tx_loc)) = tx_fn_locals.get(sub_tid).cloned() else {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fb.copy_op(cursor, op_copy);
            cursor += 1;
            continue;
        };
        let sub_has_fx = tx_has_fx_param(prog, &prog.txs[sub_tid]);
        let arg0 = arg_ranges[0].clone();

        // Classify writeback target for `arg0`
        enum WritebackTarget {
            Field {
                base_range: Range<usize>,
                field_kc: u32,
            },
            ArrayEl {
                arr_range: Range<usize>,
                idx_range: Range<usize>,
            },
            Local(u16),
            Arg(u16),
            None,
        }

        let target = {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            if arg0.len() >= 2
                && let IrOp::Bytecode(Instruction::GetField(kc)) = ops[arg0.end - 1].op
            {
                WritebackTarget::Field {
                    base_range: arg0.start..(arg0.end - 1),
                    field_kc: kc,
                }
            } else if arg0.len() >= 3
                && matches!(
                    ops[arg0.end - 1].op,
                    IrOp::Bytecode(Instruction::GetArrayEl)
                )
                && let Some(parts) = split_balanced_arg_slices(ops, arg0.start..(arg0.end - 1), 2)
            {
                WritebackTarget::ArrayEl {
                    arr_range: parts[0].clone(),
                    idx_range: parts[1].clone(),
                }
            } else if arg0.len() == 1 {
                match ops[arg0.start].op {
                    IrOp::Bytecode(Instruction::GetLocal(l)) => WritebackTarget::Local(l),
                    IrOp::Bytecode(Instruction::GetArg(p)) => WritebackTarget::Arg(p),
                    _ => WritebackTarget::None,
                }
            } else {
                WritebackTarget::None
            }
        };

        let sub_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            sub_tx_loc,
            &sub_tx_name,
        )?;

        let mut rep = Vec::new();
        let mut arg_tmps = Vec::with_capacity(arg_ranges.len().saturating_sub(1));
        for ar in arg_ranges.iter().skip(1) {
            let t = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                ar.clone(),
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(t)),
                pc_site: None,
            });
            arg_tmps.push(t);
        }

        let call_argc = (1 + arg_tmps.len() + usize::from(sub_has_fx)) as u16;
        match target {
            WritebackTarget::Field {
                base_range,
                field_kc,
            } => {
                let tmp_base =
                    alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let tmp_res = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                push_relocated_slice(
                    &mut rep,
                    &prog.modules[mod_id].tree.functions[fn_id].ops,
                    base_range,
                );
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(tmp_base)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(sub_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_base)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(field_kc)),
                    pc_site: None,
                });
                for &at in &arg_tmps {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(at)),
                        pc_site: None,
                    });
                }
                if sub_has_fx {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Undefined),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(call_argc)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(tmp_res)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_base)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_res)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutField(field_kc)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                });
            }
            WritebackTarget::ArrayEl {
                arr_range,
                idx_range,
            } => {
                let tmp_arr = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let tmp_idx = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let tmp_res = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                push_relocated_slice(
                    &mut rep,
                    &prog.modules[mod_id].tree.functions[fn_id].ops,
                    arr_range,
                );
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(tmp_arr)),
                    pc_site: None,
                });
                push_relocated_slice(
                    &mut rep,
                    &prog.modules[mod_id].tree.functions[fn_id].ops,
                    idx_range,
                );
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(tmp_idx)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(sub_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_arr)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArrayEl),
                    pc_site: None,
                });
                for &at in &arg_tmps {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(at)),
                        pc_site: None,
                    });
                }
                if sub_has_fx {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Undefined),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(call_argc)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(tmp_res)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_arr)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_res)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArrayEl),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                });
            }
            WritebackTarget::Local(l) => {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(sub_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(l)),
                    pc_site: None,
                });
                for &at in &arg_tmps {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(at)),
                        pc_site: None,
                    });
                }
                if sub_has_fx {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Undefined),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(call_argc)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(l)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                });
            }
            WritebackTarget::Arg(p) => {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(sub_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(p)),
                    pc_site: None,
                });
                for &at in &arg_tmps {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(at)),
                        pc_site: None,
                    });
                }
                if sub_has_fx {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Undefined),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(call_argc)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(p)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                });
            }
            WritebackTarget::None => {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(sub_cv)),
                    pc_site: None,
                });
                push_relocated_slice(
                    &mut rep,
                    &prog.modules[mod_id].tree.functions[fn_id].ops,
                    arg0,
                );
                for &at in &arg_tmps {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(at)),
                        pc_site: None,
                    });
                }
                if sub_has_fx {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Undefined),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(call_argc)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Drop),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                });
            }
        }

        fb.emit_replacement(cursor..(call_pos + 1), rep)
            .map_err(|e| e.to_string())?;
        cursor = call_pos + 1;
    }
    fb.finish(&mut prog.modules[mod_id].tree.functions[fn_id])
        .map_err(|e| e.to_string())
}

/// Inline `perceus-ui/nav` pure borrow helpers (`top(nav)`, `canPop(nav)`, `depth(nav)`) in `(mod_id, fn_id)`
/// so reading `top(m.nav)` borrows `m.nav.entries[m.nav.entries.length - 1].route` directly in registers
/// with zero `SubtreeEscape`!
pub(crate) fn inline_nav_read_helpers_in_fn(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    fn_id: FunctionId,
) -> Result<(), String> {
    loop {
        let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
        let mut fb = ForwardIrBuilder::new(ops_len);
        let mut cursor = 0usize;
        while cursor < ops_len {
            let nav_helper_name = {
                let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
                if let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                    ops[cursor].op
                    && let Some(ResolvedSymbol::Helper(hid)) =
                        prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
                {
                    let h = &prog.helpers[hid];
                    let h_path = &prog.modules[h.module_id].logical_path;
                    if h_path.ends_with("/nav.tsx")
                        && matches!(h.local_name.as_str(), "top" | "canPop" | "depth")
                    {
                        Some(h.local_name.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            let Some(hname) = nav_helper_name else {
                let op_copy =
                    clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
                fb.copy_op(cursor, op_copy);
                cursor += 1;
                continue;
            };

            let arg_end_opt = {
                let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
                find_n_values_end_until(ops, cursor + 1, ops_len, 1, |ae| {
                    ae < ops_len && matches!(ops[ae].op, IrOp::Bytecode(Instruction::Call(1)))
                })
            };
            let Some(arg_end) = arg_end_opt else {
                let op_copy =
                    clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
                fb.copy_op(cursor, op_copy);
                cursor += 1;
                continue;
            };
            let call_end = arg_end + 1;

            let entries_c = ensure_ir_string_const(
                &mut prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("entries"),
            )
            .map_err(|e| e.to_string())?;
            let length_c = ensure_ir_string_const(
                &mut prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("length"),
            )
            .map_err(|e| e.to_string())?;
            let route_c = ensure_ir_string_const(
                &mut prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("route"),
            )
            .map_err(|e| e.to_string())?;

            let mut rep = Vec::new();
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                (cursor + 1)..arg_end,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(entries_c)),
                pc_site: None,
            });
            match hname.as_str() {
                "depth" => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(length_c)),
                        pc_site: None,
                    });
                }
                "canPop" => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(length_c)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(1)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Gt),
                        pc_site: None,
                    });
                }
                "top" => {
                    // Re-emit `<nav>; GetField("entries")` for `.length - 1` rather than `Dup` so `perceus.rs`
                    // sees a single linear `GetArrayEl` borrow chain with zero `SubtreeEscape`!
                    push_relocated_slice(
                        &mut rep,
                        &prog.modules[mod_id].tree.functions[fn_id].ops,
                        (cursor + 1)..arg_end,
                    );
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(entries_c)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(length_c)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(1)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Sub),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArrayEl),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(route_c)),
                        pc_site: None,
                    });
                }
                _ => unreachable!(),
            }

            fb.emit_replacement(cursor..call_end, rep)
                .map_err(|e| e.to_string())?;
            cursor = call_end;
        }
        // Repeat only if a replacement happened (in case nested `top(...)` appeared inside an argument)
        if !fb
            .finish(&mut prog.modules[mod_id].tree.functions[fn_id])
            .map_err(|e| e.to_string())?
        {
            break;
        }
    }
    Ok(())
}

/// Lower `perceus-ui/nav` stack mutations (`push(d.nav, route)`, `pop(d.nav)`, `replace(d.nav, route)`, `resetTo(d.nav, route)`)
/// directly into `TreeUniqueInOut` `PackedStruct` + `E4` `ReuseArrayOp` updates on `Arg(0)`.
fn try_rewrite_nav_tx_mutation_at(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    dirty_slots: &mut DirtyRuntimeSlots,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    slice_ty: &ModelType,
    cursor: usize,
    shapes_emitted: &mut Vec<String>,
) -> Result<Option<(usize, Vec<SpannedIrOp>)>, String> {
    let nav_mut_name = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[cursor].op
        else {
            return Ok(None);
        };
        let Some(ResolvedSymbol::Helper(hid)) = prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
        else {
            return Ok(None);
        };
        let h = &prog.helpers[hid];
        if prog.modules[h.module_id].logical_path.ends_with("/nav.tsx")
            && matches!(
                h.local_name.as_str(),
                "push" | "pop" | "replace" | "resetTo"
            )
        {
            h.local_name.clone()
        } else {
            return Ok(None);
        }
    };

    let expected_argc: usize = if nav_mut_name == "pop" { 1 } else { 2 };
    let (call_pc, arg_ranges, is_dropped) = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        if cursor + 2 >= ops.len()
            || !matches!(ops[cursor + 1].op, IrOp::Bytecode(Instruction::GetArg(0)))
        {
            return Ok(None);
        }
        let mut found = None;
        for cand in (cursor + 2)..ops.len() {
            if matches!(
                ops[cand].op,
                IrOp::Bytecode(Instruction::Call(ac)) if usize::from(ac) == expected_argc
            ) && let Some(ranges) =
                split_balanced_arg_slices(ops, (cursor + 1)..cand, expected_argc)
            {
                let dropped = cand + 1 < ops.len()
                    && matches!(ops[cand + 1].op, IrOp::Bytecode(Instruction::Drop));
                found = Some((cand, ranges, dropped));
                break;
            }
        }
        let Some(f) = found else {
            return Ok(None);
        };
        f
    };
    let stmt_end = call_pc + 1 + usize::from(is_dropped);

    // Parse `arg_ranges[0]` = `GetArg(0); GetField(f0)...`
    let (nav_keys, nav_chain) = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let r0 = &arg_ranges[0];
        let mut keys = Vec::new();
        let mut names = Vec::new();
        for p in (r0.start + 1)..r0.end {
            if let IrOp::Bytecode(Instruction::GetField(kc)) = func.ops[p].op
                && let Some(fname) = ir_const_string(func, kc)
            {
                keys.push(kc);
                names.push(fname);
            } else {
                return Ok(None);
            }
        }
        (keys, names)
    };

    let nav_ty = layout
        .resolve_field_chain(slice_ty, &nav_chain)
        .unwrap_or(ModelType::PermissivePlain);
    let entries_ty = layout
        .resolve_single_field(&nav_ty, "entries")
        .unwrap_or_else(|| ModelType::Array(Box::new(ModelType::PermissivePlain)));
    let entry_ty = match &entries_ty {
        ModelType::Array(inner) => (**inner).clone(),
        _ => ModelType::PermissivePlain,
    };
    let span = prog.modules[mod_id].tree.functions[fn_id].source.span;

    let mut next_key_chain = nav_chain.clone();
    next_key_chain.push("nextKey".to_owned());
    let mut entries_chain = nav_chain.clone();
    entries_chain.push("entries".to_owned());

    let entries_c = ensure_ir_string_const(
        &mut prog.modules[mod_id].tree.functions[fn_id],
        JsString::from_static("entries"),
    )
    .map_err(|e| e.to_string())?;
    let next_key_c = ensure_ir_string_const(
        &mut prog.modules[mod_id].tree.functions[fn_id],
        JsString::from_static("nextKey"),
    )
    .map_err(|e| e.to_string())?;
    let length_c = ensure_ir_string_const(
        &mut prog.modules[mod_id].tree.functions[fn_id],
        JsString::from_static("length"),
    )
    .map_err(|e| e.to_string())?;
    let key_c = ensure_ir_string_const(
        &mut prog.modules[mod_id].tree.functions[fn_id],
        JsString::from_static("key"),
    )
    .map_err(|e| e.to_string())?;
    let route_c = ensure_ir_string_const(
        &mut prog.modules[mod_id].tree.functions[fn_id],
        JsString::from_static("route"),
    )
    .map_err(|e| e.to_string())?;

    // Check `NavEntry` schema field order (`key` before `route` or `route` before `key`)
    let route_first = match &entry_ty {
        ModelType::Struct(sid) => layout.structs[*sid]
            .fields
            .first()
            .is_some_and(|f| f.name == "route"),
        _ => false,
    };

    let mut rep = Vec::new();
    match nav_mut_name.as_str() {
        "pop" => {
            let can_pop_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in &nav_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(entries_c)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(length_c)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Gt),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::SetLocal(can_pop_tmp)),
                pc_site: None,
            });
            let jf_pos = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            let (pop_name, pop_loc) =
                cache.ensure_nested_array_op(slice_ty, &entries_chain, "pop", mod_id, span)?;
            let pop_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                pop_loc,
                &pop_name,
            )?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(pop_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });

            let spath = ModelPath::ArrayStructure(entries_chain.clone());
            let epath = ModelPath::ArrayElements(entries_chain);
            let mask = dirty
                .domains
                .get(dom_id)
                .map(|d| d.write_mask_for([&spath, &epath]))
                .unwrap_or_default();
            append_dirty_mask_or_ir(
                prog,
                extra_closures,
                dirty_slots,
                mod_id,
                fn_id,
                dom_id,
                &mask,
                &mut rep,
            )?;

            let end_if = rep.len();
            rep[jf_pos].op = IrOp::Bytecode(Instruction::IfFalse(end_if as u32));
            if !is_dropped {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(can_pop_tmp)),
                    pc_site: None,
                });
            }
            shapes_emitted.push(format!("nav-pop:{pop_name}"));
        }
        "push" | "replace" | "resetTo" => {
            let route_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let key_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let entry_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;

            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                arg_ranges[1].clone(),
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(route_tmp)),
                pc_site: None,
            });

            // `key_tmp = d.nav.nextKey`
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in &nav_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(next_key_c)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(key_tmp)),
                pc_site: None,
            });

            // `d.nav.nextKey = key_tmp + 1`
            let (nk_name, nk_loc) =
                cache.ensure_path_setter(slice_ty, &next_key_chain, mod_id, span)?;
            let nk_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                nk_loc,
                &nk_name,
            )?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(nk_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(key_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Add),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(2)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });

            // Construct `entry_tmp = { key: key_tmp, route: route_tmp }` in exact `C5` schema field order!
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Object),
                pc_site: None,
            });
            if route_first {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(route_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::DefineField(route_c)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(key_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::DefineField(key_c)),
                    pc_site: None,
                });
            } else {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(key_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::DefineField(key_c)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(route_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::DefineField(route_c)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(entry_tmp)),
                pc_site: None,
            });

            if nav_mut_name == "resetTo" {
                let (clr_name, clr_loc) = cache.ensure_nested_array_op(
                    slice_ty,
                    &entries_chain,
                    "clear",
                    mod_id,
                    span,
                )?;
                let clr_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    clr_loc,
                    &clr_name,
                )?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(clr_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(1)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
            }

            if nav_mut_name == "replace" {
                let last_idx_tmp =
                    alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                for &kc in &nav_keys {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(kc)),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(entries_c)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(length_c)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(1)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Sub),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(last_idx_tmp)),
                    pc_site: None,
                });

                let (set_name, set_loc) =
                    cache.ensure_nested_array_op(slice_ty, &entries_chain, "set", mod_id, span)?;
                let set_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    set_loc,
                    &set_name,
                )?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(set_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(last_idx_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(entry_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(3)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
                shapes_emitted.push(format!("nav-replace:{set_name}"));
            } else {
                let (psh_name, psh_loc) =
                    cache.ensure_nested_array_op(slice_ty, &entries_chain, "push", mod_id, span)?;
                let psh_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    psh_loc,
                    &psh_name,
                )?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(psh_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(entry_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(2)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
                shapes_emitted.push(format!("nav-{nav_mut_name}:{psh_name}"));
            }

            let nk_path = ModelPath::Field(next_key_chain);
            let spath = ModelPath::ArrayStructure(entries_chain.clone());
            let epath = ModelPath::ArrayElements(entries_chain);
            let mask = dirty
                .domains
                .get(dom_id)
                .map(|d| d.write_mask_for([&nk_path, &spath, &epath]))
                .unwrap_or_default();
            append_dirty_mask_or_ir(
                prog,
                extra_closures,
                dirty_slots,
                mod_id,
                fn_id,
                dom_id,
                &mask,
                &mut rep,
            )?;

            if !is_dropped {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                });
            }
        }
        _ => unreachable!(),
    }

    Ok(Some((stmt_end, rep)))
}

/// Inline `const s = d.a.b;` linear-heap local aliases inside `fn_id` so no local variable holds
/// a second reference to a linear sub-object across `CallLinear` updates on `Arg(0)`.
/// Lower `for (const/let x of d[.f0...fk]) { ... }` over linear model arrays into a straight-line
/// index loop `for (let i = 0; i < d[.f0...fk].length; i++) { const x = d[.f0...fk][i]; ... }`
/// so `ForOfStart` never creates a retaining JS iterator object (`Programming Model §3.2`).
/// Returns `true` if at least one `for...of` loop was lowered.
pub(crate) fn lower_for_of_model_arrays_in_fn(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    fn_id: FunctionId,
    slice_ty: &ModelType,
) -> Result<bool, String> {
    struct ForOfMatch {
        expr_jump: usize,
        assign_target: usize,
        body_jump: usize,
        body_target: usize,
        next_target: usize,
        break_target: usize,
        key_consts: Vec<u32>,
        trailing_closes: Vec<SpannedIrOp>,
    }

    let mut lowered_any = false;
    loop {
        // Find one matching `for...of` over `Arg(0)[.f0...fk]` whose type is `ModelType::Array(_)`.
        // Prefer innermost matches (smallest span) so nested `for...of` loops unwind cleanly.
        let found = {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            let ops = &func.ops;
            let mut best: Option<ForOfMatch> = None;
            for expr_jump in 0..ops.len() {
                let IrOp::Bytecode(Instruction::Goto(et_u32)) = ops[expr_jump].op else {
                    continue;
                };
                let assign_target = expr_jump + 1;
                let expr_target = et_u32 as usize;
                if expr_target <= assign_target || expr_target >= ops.len() {
                    continue;
                }
                let body_jump = expr_target - 1;
                let IrOp::Bytecode(Instruction::Goto(bt_u32)) = ops[body_jump].op else {
                    continue;
                };
                let body_target = bt_u32 as usize;
                if body_target <= expr_target || body_target >= ops.len() {
                    continue;
                }
                let Some(for_of_pc) = (expr_target..body_target)
                    .find(|&p| matches!(ops[p].op, IrOp::Bytecode(Instruction::ForOfStart)))
                else {
                    continue;
                };
                if for_of_pc + 2 != body_target {
                    continue;
                }
                let IrOp::Bytecode(Instruction::Goto(nt_u32)) = ops[for_of_pc + 1].op else {
                    continue;
                };
                let next_target = nt_u32 as usize;
                if next_target < body_target || next_target + 3 >= ops.len() {
                    continue;
                }
                let break_target = next_target + 3;
                if !matches!(
                    ops[next_target].op,
                    IrOp::Bytecode(Instruction::ForOfNext(0))
                ) || !matches!(
                    ops[next_target + 1].op,
                    IrOp::Bytecode(Instruction::IfFalse(at)) if at as usize == assign_target
                ) || !matches!(ops[next_target + 2].op, IrOp::Bytecode(Instruction::Drop))
                    || !matches!(
                        ops[break_target].op,
                        IrOp::Bytecode(Instruction::IteratorClose)
                    )
                {
                    continue;
                }

                // Parse `expr_target..for_of_pc`: `[UiMark*]; GetArg(0); (GetField(kc)|UiMark)*; (CloseLocal|UiMark)*`
                let mut p = expr_target;
                while p < for_of_pc && matches!(ops[p].op, IrOp::UiMark(_)) {
                    p += 1;
                }
                if p >= for_of_pc || !matches!(ops[p].op, IrOp::Bytecode(Instruction::GetArg(0))) {
                    continue;
                }
                p += 1;
                let mut key_consts = Vec::new();
                let mut field_names = Vec::new();
                let mut trailing_closes = Vec::new();
                let mut in_trailing = false;
                let mut ok = true;
                while p < for_of_pc {
                    match ops[p].op {
                        IrOp::UiMark(_) => p += 1,
                        IrOp::LeaveScope(_)
                        | IrOp::EnterScope(_)
                        | IrOp::Bytecode(Instruction::CloseLocal(_)) => {
                            in_trailing = true;
                            trailing_closes.push(clone_spanned_ir_op(&ops[p]));
                            p += 1;
                        }
                        IrOp::Bytecode(Instruction::GetField(kc)) if !in_trailing => {
                            if let Some(fname) = ir_const_string(func, kc) {
                                key_consts.push(kc);
                                field_names.push(fname);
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
                if !ok {
                    continue;
                }
                let resolved_ty = if field_names.is_empty() {
                    Some(slice_ty.clone())
                } else {
                    layout.resolve_field_chain(slice_ty, &field_names)
                };
                if !matches!(resolved_ty, Some(ModelType::Array(_))) {
                    continue;
                }

                let span_len = break_target - expr_jump;
                if best
                    .as_ref()
                    .is_none_or(|b| span_len < (b.break_target - b.expr_jump))
                {
                    best = Some(ForOfMatch {
                        expr_jump,
                        assign_target,
                        body_jump,
                        body_target,
                        next_target,
                        break_target,
                        key_consts,
                        trailing_closes,
                    });
                }
            }
            best
        };

        let Some(ForOfMatch {
            expr_jump,
            assign_target,
            body_jump,
            body_target,
            next_target,
            break_target,
            key_consts,
            trailing_closes,
        }) = found
        else {
            break;
        };

        let old_end = break_target + 1;
        let idx_loc = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
        let length_c = ensure_ir_string_const(
            &mut prog.modules[mod_id].tree.functions[fn_id],
            JsString::from_static("length"),
        )
        .map_err(|e| e.to_string())?;

        // Identify abrupt-exit `IteratorClose` / `IteratorClosePreserve` inside `body_target..next_target`
        // belonging to THIS loop (one per `Return`, one per `Goto` exiting `expr_jump..=break_target`).
        let mut skip_pcs: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            for p in body_target..next_target {
                match ops[p].op {
                    IrOp::Bytecode(Instruction::Return) => {
                        let mut q = p;
                        while q > body_target {
                            q -= 1;
                            if skip_pcs.contains(&q) {
                                continue;
                            }
                            match ops[q].op {
                                IrOp::Bytecode(Instruction::IteratorClosePreserve) => {
                                    skip_pcs.insert(q);
                                    break;
                                }
                                IrOp::UiMark(_)
                                | IrOp::LeaveScope(_)
                                | IrOp::Bytecode(Instruction::CloseLocal(_)) => {}
                                _ => break,
                            }
                        }
                    }
                    IrOp::Bytecode(Instruction::Goto(t_u32)) => {
                        let t = t_u32 as usize;
                        if t < expr_jump || t > break_target {
                            let mut q = p;
                            while q > body_target {
                                q -= 1;
                                if skip_pcs.contains(&q) {
                                    continue;
                                }
                                match ops[q].op {
                                    IrOp::Bytecode(Instruction::IteratorClose) => {
                                        skip_pcs.insert(q);
                                        break;
                                    }
                                    IrOp::UiMark(_)
                                    | IrOp::LeaveScope(_)
                                    | IrOp::Bytecode(Instruction::CloseLocal(_)) => {}
                                    _ => break,
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Assemble replacement IR for `expr_jump..old_end`:
        //   [trailing_closes]
        //   PushI32(0); PutLocal(idx_loc); Goto(loop_cond)
        // loop_body:
        //   GetArg(0); GetField(k0)...; GetLocal(idx_loc); GetArrayEl
        //   <assign_ops (straight-line, zero intervening label!)>
        //   <body_ops (with abrupt IteratorClose* removed)>
        // loop_step:
        //   GetLocal(idx_loc); PushI32(1); Add; PutLocal(idx_loc)
        // loop_cond:
        //   GetLocal(idx_loc); GetArg(0); GetField(k0)...; GetField("length"); Lt; IfTrue(loop_body)
        // loop_end (= expr_jump + rep.len())
        let mut rep: Vec<SpannedIrOp> = Vec::new();
        rep.extend(trailing_closes);
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PushI32(0)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutLocal(idx_loc)),
            pc_site: None,
        });
        let goto_cond_pos = rep.len();
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Goto(0)),
            pc_site: None,
        });

        let loop_body_rel = rep.len();
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArg(0)),
            pc_site: None,
        });
        for &kc in &key_consts {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(kc)),
                pc_site: None,
            });
        }
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(idx_loc)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArrayEl),
            pc_site: None,
        });

        let mut old_to_new: BTreeMap<usize, usize> = BTreeMap::new();
        let copy_start_rel = rep.len();
        {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            for (old_pc, op) in ops.iter().enumerate().take(body_jump).skip(assign_target) {
                old_to_new.insert(old_pc, rep.len());
                rep.push(clone_spanned_ir_op(op));
            }
            old_to_new.insert(body_jump, rep.len());
            for (old_pc, op) in ops.iter().enumerate().take(next_target).skip(body_target) {
                old_to_new.insert(old_pc, rep.len());
                if !skip_pcs.contains(&old_pc) {
                    rep.push(clone_spanned_ir_op(op));
                }
            }
        }
        let copy_end_rel = rep.len();

        let loop_step_rel = rep.len();
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(idx_loc)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PushI32(1)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Add),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutLocal(idx_loc)),
            pc_site: None,
        });

        let loop_cond_rel = rep.len();
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(idx_loc)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArg(0)),
            pc_site: None,
        });
        for &kc in &key_consts {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(kc)),
                pc_site: None,
            });
        }
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetField(length_c)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Lt),
            pc_site: None,
        });
        let loop_end_rel = rep.len() + 1;
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::IfTrue(
                u32::try_from(expr_jump + loop_body_rel)
                    .map_err(|_| "IR loop body target overflow".to_owned())?,
            )),
            pc_site: None,
        });
        rep[goto_cond_pos].op = IrOp::Bytecode(Instruction::Goto(
            u32::try_from(expr_jump + loop_cond_rel)
                .map_err(|_| "IR loop cond target overflow".to_owned())?,
        ));

        let delta = (rep.len() as isize) - ((old_end - expr_jump) as isize);

        // Relocate jumps inside the copied `assign_ops` and `body_ops` to final absolute PCs
        for sop in &mut rep[copy_start_rel..copy_end_rel] {
            if let IrOp::Bytecode(ref mut insn) = sop.op
                && let Some(target) = instruction_jump_target_mut(insn)
                && *target != u32::MAX
            {
                let old_t = *target as usize;
                let new_abs = if old_t == next_target {
                    expr_jump + loop_step_rel
                } else if old_t == break_target || old_t == old_end {
                    expr_jump + loop_end_rel
                } else if let Some(&new_rel) = old_to_new.get(&old_t) {
                    expr_jump + new_rel
                } else if old_t < expr_jump {
                    old_t
                } else {
                    ((old_t as isize) + delta) as usize
                };
                *target = u32::try_from(new_abs)
                    .map_err(|_| "IR for-of jump target overflow".to_owned())?;
            }
        }

        // Relocate external jumps outside `expr_jump..old_end` and splice directly
        let func = &mut prog.modules[mod_id].tree.functions[fn_id];
        for (idx, sop) in func.ops.iter_mut().enumerate() {
            if idx >= expr_jump && idx < old_end {
                continue;
            }
            if let IrOp::Bytecode(ref mut insn) = sop.op
                && let Some(target) = instruction_jump_target_mut(insn)
                && *target != u32::MAX
            {
                let t = *target as usize;
                if t >= old_end {
                    let shifted = (t as isize) + delta;
                    *target = u32::try_from(shifted)
                        .map_err(|_| "IR external jump shift overflow".to_owned())?;
                }
            }
        }
        for scoped in &mut func.scoped_functions {
            if scoped.authored_closure >= old_end {
                scoped.authored_closure = ((scoped.authored_closure as isize) + delta) as usize;
            }
        }
        func.ops.splice(expr_jump..old_end, rep);
        lowered_any = true;
    }
    Ok(lowered_any)
}

fn has_external_jump_into(ops: &[SpannedIrOp], range: Range<usize>) -> bool {
    if range.len() <= 1 {
        return false;
    }
    let inner_start = range.start + 1;
    let inner_end = range.end;
    for (idx, sop) in ops.iter().enumerate() {
        if idx >= range.start && idx < range.end {
            continue;
        }
        let target = match sop.op {
            IrOp::Bytecode(
                Instruction::Goto(t)
                | Instruction::IfFalse(t)
                | Instruction::IfTrue(t)
                | Instruction::Catch(t)
                | Instruction::Gosub(t),
            ) => Some(t as usize),
            _ => None,
        };
        if let Some(t) = target
            && t >= inner_start
            && t < inner_end
        {
            return true;
        }
    }
    false
}

fn inline_linear_slice_local_aliases(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    fn_id: FunctionId,
    slice_ty: &ModelType,
) -> Result<bool, String> {
    let mut changed_any = false;
    for _ in 0..4 {
        let hoisted = hoist_pure_scalar_indices_in_alias_inits(prog, mod_id, fn_id)?;
        let inlined =
            inline_linear_slice_local_aliases_once(prog, layout, mod_id, fn_id, slice_ty)?;
        changed_any |= hoisted || inlined;
        if !inlined {
            break;
        }
    }
    Ok(changed_any)
}

/// Pre-pass for `inline_linear_slice_local_aliases`: when a single-write local `l` is initialized
/// by a `GetArg(0)` chain containing `[<pure_scalar_expr>]` (`GetArrayEl`) where `<pure_scalar_expr>`
/// has more than 1 op (such as `m.lists[m.activeListIndex]` or `m.items[m.items.length - 1]`),
/// hoist `<pure_scalar_expr>` into a fresh single-write temp local `tmp_idx` immediately before
/// `GetArg(0)` so JavaScript evaluation-order semantics are preserved even if fields read inside
/// `<pure_scalar_expr>` are mutated later in the transaction!
fn hoist_pure_scalar_indices_in_alias_inits(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    fn_id: FunctionId,
) -> Result<bool, String> {
    let candidate_locals: Vec<u16> = prog.modules[mod_id].tree.functions[fn_id]
        .bindings
        .iter()
        .filter_map(|b| match (b.kind, b.storage) {
            (BindingKind::Lexical { .. } | BindingKind::Normal, BindingStorage::Local(l)) => {
                Some(l)
            }
            _ => None,
        })
        .collect();
    if candidate_locals.is_empty() {
        return Ok(false);
    }

    let is_local_write = |op: &IrOp, target: u16| -> bool {
        matches!(
            op,
            IrOp::Bytecode(
                Instruction::InitializeLocal(x)
                    | Instruction::PutLocal(x)
                    | Instruction::PutLocalCheck(x)
                    | Instruction::SetLocal(x)
                    | Instruction::SetLocalCheck(x)
            ) if *x == target
        )
    };
    let is_pure_scalar_op = |op: &IrOp| -> bool {
        matches!(
            op,
            IrOp::UiMark(_)
                | IrOp::PushConstant(_)
                | IrOp::Bytecode(
                    Instruction::GetArg(_)
                        | Instruction::GetLocal(_)
                        | Instruction::GetLocalCheck(_)
                        | Instruction::GetField(_)
                        | Instruction::PushI32(_)
                        | Instruction::Add
                        | Instruction::Sub
                        | Instruction::Mul
                        | Instruction::Div
                        | Instruction::Mod
                        | Instruction::BitOr
                        | Instruction::BitAnd
                        | Instruction::BitXor
                        | Instruction::Shl
                        | Instruction::Sar
                        | Instruction::Shr
                        | Instruction::Plus
                        | Instruction::Neg
                )
        )
    };

    // Plan non-overlapping edits: `(chain_start, idx_ranges_within_chain)`
    let mut plans: Vec<(usize, usize, Vec<Range<usize>>)> = Vec::new();
    {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        let mut i = 0usize;
        while i < ops.len() {
            if matches!(ops[i].op, IrOp::Bytecode(Instruction::GetArg(0))) {
                let mut j = i + 1;
                let mut multi_op_idx_ranges: Vec<Range<usize>> = Vec::new();
                let mut chain_ok = true;
                while j < ops.len() {
                    if matches!(ops[j].op, IrOp::UiMark(_)) {
                        j += 1;
                        continue;
                    }
                    if matches!(ops[j].op, IrOp::Bytecode(Instruction::GetField(_))) {
                        j += 1;
                        continue;
                    }
                    if matches!(
                        ops[j].op,
                        IrOp::Bytecode(Instruction::InitializeLocal(_) | Instruction::PutLocal(_))
                    ) {
                        break;
                    }
                    // Try matching `<pure_idx_expr>; GetArrayEl`
                    if let Some(ie) = find_n_values_end_until(ops, j, ops.len(), 1, |end_p| {
                        end_p < ops.len()
                            && matches!(ops[end_p].op, IrOp::Bytecode(Instruction::GetArrayEl))
                    }) {
                        let non_mark_cnt = ops[j..ie]
                            .iter()
                            .filter(|s| !matches!(s.op, IrOp::UiMark(_)))
                            .count();
                        let all_pure = ops[j..ie].iter().all(|s| is_pure_scalar_op(&s.op));
                        if !all_pure || non_mark_cnt == 0 {
                            chain_ok = false;
                            break;
                        }
                        if non_mark_cnt > 1 {
                            multi_op_idx_ranges.push(j..ie);
                        }
                        j = ie + 1;
                    } else {
                        chain_ok = false;
                        break;
                    }
                }
                if chain_ok
                    && !multi_op_idx_ranges.is_empty()
                    && j < ops.len()
                    && let IrOp::Bytecode(
                        Instruction::InitializeLocal(l) | Instruction::PutLocal(l),
                    ) = ops[j].op
                    && candidate_locals.contains(&l)
                    && !has_external_jump_into(ops, i..(j + 1))
                    && ops.iter().filter(|s| is_local_write(&s.op, l)).count() == 1
                {
                    plans.push((i, j + 1, multi_op_idx_ranges));
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
    }

    if plans.is_empty() {
        return Ok(false);
    }

    let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    let mut plan_by_start: BTreeMap<usize, (usize, Vec<Range<usize>>)> = BTreeMap::new();
    for (st, en, ranges) in plans {
        plan_by_start.insert(st, (en, ranges));
    }

    let mut fb = ForwardIrBuilder::new(ops_len);
    let mut idx = 0usize;
    while idx < ops_len {
        if let Some((end_excl, idx_ranges)) = plan_by_start.remove(&idx) {
            let mut rep = Vec::new();
            let mut hoisted_tmps = Vec::with_capacity(idx_ranges.len());
            for r in &idx_ranges {
                let tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                push_relocated_slice(
                    &mut rep,
                    &prog.modules[mod_id].tree.functions[fn_id].ops,
                    r.clone(),
                );
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(tmp)),
                    pc_site: None,
                });
                hoisted_tmps.push((r.clone(), tmp));
            }
            let mut cur = idx;
            let mut h_cursor = 0usize;
            while cur < end_excl {
                if h_cursor < hoisted_tmps.len() && cur == hoisted_tmps[h_cursor].0.start {
                    let (ref hr, tmp) = hoisted_tmps[h_cursor];
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(tmp)),
                        pc_site: None,
                    });
                    cur = hr.end;
                    h_cursor += 1;
                } else {
                    rep.push(clone_spanned_ir_op(
                        &prog.modules[mod_id].tree.functions[fn_id].ops[cur],
                    ));
                    cur += 1;
                }
            }
            fb.emit_replacement(idx..end_excl, rep)
                .map_err(|e| e.to_string())?;
            idx = end_excl;
            continue;
        }
        let op_copy = clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[idx]);
        fb.copy_op(idx, op_copy);
        idx += 1;
    }
    fb.finish(&mut prog.modules[mod_id].tree.functions[fn_id])
        .map_err(|e| e.to_string())?;
    Ok(true)
}

fn inline_linear_slice_local_aliases_once(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    fn_id: FunctionId,
    slice_ty: &ModelType,
) -> Result<bool, String> {
    let const_locals: Vec<u16> = prog.modules[mod_id].tree.functions[fn_id]
        .bindings
        .iter()
        .filter_map(|b| match (b.kind, b.storage) {
            (BindingKind::Lexical { .. } | BindingKind::Normal, BindingStorage::Local(l)) => {
                Some(l)
            }
            _ => None,
        })
        .collect();
    if const_locals.is_empty() {
        return Ok(false);
    }

    #[derive(Clone)]
    enum AliasIndexOp {
        Bytecode(Instruction),
        PushConstant(u32),
    }

    #[derive(Clone)]
    enum AliasSeg {
        Field(u32),
        Index(AliasIndexOp),
    }

    let is_local_write = |op: &IrOp, target: u16| -> bool {
        matches!(
            op,
            IrOp::Bytecode(
                Instruction::InitializeLocal(x)
                    | Instruction::PutLocal(x)
                    | Instruction::PutLocalCheck(x)
                    | Instruction::SetLocal(x)
                    | Instruction::SetLocalCheck(x)
            ) if *x == target
        )
    };
    let is_structural_array_mut_op =
        |func: &FunctionIr, op: &IrOp, arr_field_names: &[String]| -> bool {
            match op {
                IrOp::Bytecode(Instruction::GetField2(kc)) => ir_const_string(func, *kc)
                    .is_some_and(|m| {
                        matches!(
                            m.as_str(),
                            "pop"
                                | "shift"
                                | "unshift"
                                | "insert"
                                | "removeAt"
                                | "removeWhere"
                                | "splice"
                                | "clear"
                                | "truncate"
                                | "sortBy"
                                | "reverse"
                                | "swap"
                                | "move"
                        )
                    }),
                IrOp::Bytecode(Instruction::PutField(kc)) => ir_const_string(func, *kc)
                    .is_some_and(|f| f == "length" || arr_field_names.iter().any(|af| af == &f)),
                _ => false,
            }
        };

    // Match arbitrary-depth `GetArg(0); (GetField(k) | <1-op scalar idx>; GetArrayEl)+; (InitializeLocal(l) | PutLocal(l))`
    // where the resolved `ModelType` `is_linear_heap()`.
    let mut aliases: BTreeMap<u16, (usize, usize, Vec<AliasSeg>)> = BTreeMap::new();
    {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        let mut i = 0usize;
        while i < ops.len() {
            if matches!(ops[i].op, IrOp::Bytecode(Instruction::GetArg(0))) {
                let mut j = i + 1;
                let mut segs: Vec<AliasSeg> = Vec::new();
                let mut cur_ty: Option<ModelType> = Some(slice_ty.clone());
                let mut idx_locals_used: Vec<u16> = Vec::new();
                let mut indexed_arr_fields: Vec<String> = Vec::new();
                let mut last_field_name: Option<String> = None;

                while j < ops.len() {
                    if matches!(ops[j].op, IrOp::UiMark(_)) {
                        j += 1;
                        continue;
                    }
                    if let IrOp::Bytecode(Instruction::GetField(kc)) = ops[j].op
                        && let Some(fname) = ir_const_string(func, kc)
                    {
                        cur_ty = cur_ty
                            .as_ref()
                            .and_then(|t| layout.resolve_single_field(t, &fname));
                        last_field_name = Some(fname);
                        segs.push(AliasSeg::Field(kc));
                        j += 1;
                        continue;
                    }
                    let idx_op_opt: Option<(AliasIndexOp, Option<u16>)> = match &ops[j].op {
                        IrOp::Bytecode(
                            ins @ (Instruction::GetLocal(il) | Instruction::GetLocalCheck(il)),
                        ) => Some((AliasIndexOp::Bytecode(ins.clone()), Some(*il))),
                        IrOp::Bytecode(ins @ Instruction::GetArg(a)) if *a > 0 => {
                            Some((AliasIndexOp::Bytecode(ins.clone()), None))
                        }
                        IrOp::Bytecode(ins @ Instruction::PushI32(_)) => {
                            Some((AliasIndexOp::Bytecode(ins.clone()), None))
                        }
                        IrOp::PushConstant(c) => Some((AliasIndexOp::PushConstant(*c), None)),
                        _ => None,
                    };
                    if let Some((idx_op, idx_loc_opt)) = idx_op_opt {
                        let mut k = j + 1;
                        while k < ops.len() && matches!(ops[k].op, IrOp::UiMark(_)) {
                            k += 1;
                        }
                        if k < ops.len()
                            && matches!(ops[k].op, IrOp::Bytecode(Instruction::GetArrayEl))
                        {
                            cur_ty = match cur_ty {
                                Some(ModelType::Array(inner)) => Some(*inner),
                                _ => None,
                            };
                            if let Some(il) = idx_loc_opt {
                                idx_locals_used.push(il);
                            }
                            if let Some(af) = last_field_name.take() {
                                indexed_arr_fields.push(af);
                            }
                            segs.push(AliasSeg::Index(idx_op));
                            j = k + 1;
                            continue;
                        }
                    }
                    break;
                }

                while j < ops.len() && matches!(ops[j].op, IrOp::UiMark(_)) {
                    j += 1;
                }
                if !segs.is_empty()
                    && j < ops.len()
                    && let IrOp::Bytecode(
                        Instruction::InitializeLocal(l) | Instruction::PutLocal(l),
                    ) = ops[j].op
                    && const_locals.contains(&l)
                    && !idx_locals_used.contains(&l)
                    && !has_external_jump_into(ops, i..(j + 1))
                    && cur_ty.as_ref().is_some_and(ModelType::is_linear_heap)
                    && ops.iter().filter(|s| is_local_write(&s.op, l)).count() == 1
                {
                    let mut min_read = usize::MAX;
                    let mut max_read = 0usize;
                    let mut has_read = false;
                    for (ridx, sop) in ops.iter().enumerate() {
                        if matches!(
                            sop.op,
                            IrOp::Bytecode(
                                Instruction::GetLocal(x) | Instruction::GetLocalCheck(x)
                            ) if x == l
                        ) {
                            has_read = true;
                            min_read = min_read.min(ridx);
                            max_read = max_read.max(ridx);
                        }
                    }
                    let has_index_seg = segs.iter().any(|s| matches!(s, AliasSeg::Index(_)));
                    let range_safe = !has_read
                        || (min_read > j
                            && idx_locals_used.iter().all(|&il| {
                                !ops[(j + 1)..=max_read]
                                    .iter()
                                    .any(|s| is_local_write(&s.op, il))
                            })
                            && (!has_index_seg
                                || !ops[(j + 1)..=max_read].iter().any(|s| {
                                    is_structural_array_mut_op(func, &s.op, &indexed_arr_fields)
                                })));
                    if range_safe {
                        aliases.insert(l, (i, j + 1, segs));
                        i = j + 1;
                        continue;
                    }
                }
            }
            i += 1;
        }
    }

    if aliases.is_empty() {
        return Ok(false);
    }

    // Replace every alias initializer with `Undefined; InitializeLocal(l)` and every
    // `GetLocal(l)` / `GetLocalCheck(l)` with `GetArg(0); <segs>` in one forward pass.
    let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    let mut init_ranges: BTreeMap<usize, (usize, SpannedIrOp)> = BTreeMap::new();
    {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        for &(start_p, end_excl, _) in aliases.values() {
            init_ranges.insert(start_p, (end_excl, clone_spanned_ir_op(&ops[end_excl - 1])));
        }
    }

    let mut fb = ForwardIrBuilder::new(ops_len);
    let mut idx = 0usize;
    while idx < ops_len {
        if let Some((end_excl, init_op)) = init_ranges.remove(&idx) {
            let rep = vec![
                SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                },
                init_op,
            ];
            fb.emit_replacement(idx..end_excl, rep)
                .map_err(|e| e.to_string())?;
            idx = end_excl;
            continue;
        }
        let segs_opt = match prog.modules[mod_id].tree.functions[fn_id].ops[idx].op {
            IrOp::Bytecode(Instruction::GetLocal(x) | Instruction::GetLocalCheck(x)) => {
                aliases.get(&x).map(|(_, _, s)| s)
            }
            _ => None,
        };
        if let Some(segs) = segs_opt {
            let mut rep = Vec::with_capacity(1 + segs.len() * 2);
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for seg in segs {
                match seg {
                    AliasSeg::Field(kc) => {
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetField(*kc)),
                            pc_site: None,
                        });
                    }
                    AliasSeg::Index(idx_op) => {
                        let ir_idx = match idx_op {
                            AliasIndexOp::Bytecode(ins) => IrOp::Bytecode(ins.clone()),
                            AliasIndexOp::PushConstant(c) => IrOp::PushConstant(*c),
                        };
                        rep.push(SpannedIrOp {
                            op: ir_idx,
                            pc_site: None,
                        });
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetArrayEl),
                            pc_site: None,
                        });
                    }
                }
            }
            fb.emit_replacement(idx..(idx + 1), rep)
                .map_err(|e| e.to_string())?;
            idx += 1;
            continue;
        }
        let op_copy = clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[idx]);
        fb.copy_op(idx, op_copy);
        idx += 1;
    }
    fb.finish(&mut prog.modules[mod_id].tree.functions[fn_id])
        .map_err(|e| e.to_string())?;

    Ok(true)
}

fn clone_relocated_ir_slice(src: &[SpannedIrOp], range: Range<usize>) -> Vec<SpannedIrOp> {
    let mut out = Vec::with_capacity(range.len());
    for i in range.clone() {
        let mut c = clone_spanned_ir_op(&src[i]);
        if let IrOp::Bytecode(ref mut insn) = c.op
            && let Some(t) = instruction_jump_target_mut(insn)
        {
            let old_t = *t as usize;
            if old_t >= range.start && old_t <= range.end {
                *t = (old_t - range.start) as u32;
            }
        }
        out.push(c);
    }
    out
}

fn shift_internal_jumps(ops: &mut [SpannedIrOp], range: Range<usize>, base_offset: usize) {
    for sop in &mut ops[range] {
        if let IrOp::Bytecode(ref mut insn) = sop.op
            && let Some(t) = instruction_jump_target_mut(insn)
        {
            *t = (*t as usize + base_offset) as u32;
        }
    }
}

fn push_relocated_slice(dst: &mut Vec<SpannedIrOp>, src: &[SpannedIrOp], range: Range<usize>) {
    let base = dst.len();
    let mut part = clone_relocated_ir_slice(src, range);
    let plen = part.len();
    shift_internal_jumps(&mut part, 0..plen, base);
    dst.extend(part);
}

/// Decouple any child closure inside `(mod_id, fn_id)` (such as an `fx.request(..., (r) => subTx(m, r))`
/// delivery callback) from `fn_id`'s `Arg(0)` (`m`) so `fn_id` has zero closure capture of `Arg(0)`!
pub(crate) fn decouple_tx_fx_callbacks_from_param0(
    prog: &mut LinkedProgram,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    linker: &mut ModuleIrLinker,
    next_uid: &mut usize,
    mod_id: ModuleId,
    fn_id: FunctionId,
) -> Result<(), String> {
    let p0_local = {
        let tree = &prog.modules[mod_id].tree;
        let func = &tree.functions[fn_id];
        let p0_name = func
            .parameters
            .first()
            .and_then(|n| *n)
            .map(|nid| tree.names.name(nid));
        p0_name.and_then(|pn| {
            func.bindings.iter().find_map(|b| match b.storage {
                BindingStorage::Local(l) if tree.names.name(b.name) == pn => Some(l),
                _ => None,
            })
        })
    };

    let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    let mut fn_fb = ForwardIrBuilder::new(ops_len);
    for cursor in 0..ops_len {
        let cb_fid_opt = {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            if let IrOp::MakeClosure(mc) = func.ops[cursor].op
                && let Some(IrConstant::Child(cfid)) = func.constants.get(mc as usize)
            {
                Some(*cfid)
            } else {
                None
            }
        };
        let Some(cb_fid) = cb_fid_opt else {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fn_fb.copy_op(cursor, op_copy);
            continue;
        };

        let m_cv_opt = prog.modules[mod_id].tree.functions[cb_fid]
            .closure_variables
            .iter()
            .position(|cv| match cv.source {
                ClosureSource::ParentArgument(0) => true,
                ClosureSource::ParentLocal(l) => Some(l) == p0_local,
                _ => false,
            })
            .map(|i| i as u16);

        let Some(m_cv) = m_cv_opt else {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fn_fb.copy_op(cursor, op_copy);
            continue;
        };

        let mut pre_capture_ops: Vec<SpannedIrOp> = Vec::new();
        let cb_len = prog.modules[mod_id].tree.functions[cb_fid].ops.len();
        let mut cb_fb = ForwardIrBuilder::new(cb_len);
        let mut idx = 0usize;
        while idx < cb_len {
            let is_m_read = matches!(
                prog.modules[mod_id].tree.functions[cb_fid].ops[idx].op,
                IrOp::Bytecode(Instruction::GetVarRef(c) | Instruction::GetVarRefCheck(c)) if c == m_cv
            );
            if !is_m_read {
                let op_copy =
                    clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[cb_fid].ops[idx]);
                cb_fb.copy_op(idx, op_copy);
                idx += 1;
                continue;
            }
            let mut field_names = Vec::new();
            let mut p = idx + 1;
            while p < cb_len {
                if let IrOp::Bytecode(Instruction::GetField(kc)) =
                    prog.modules[mod_id].tree.functions[cb_fid].ops[p].op
                    && let Some(fnm) =
                        ir_const_string(&prog.modules[mod_id].tree.functions[cb_fid], kc)
                {
                    field_names.push(fnm);
                    p += 1;
                } else {
                    break;
                }
            }

            if field_names.is_empty() {
                // Standalone `m` passed as root `TxTarget` (`arg 0`) to `subTx(m, r)` -> `Null`!
                let pc_site = prog.modules[mod_id].tree.functions[cb_fid].ops[idx].pc_site;
                cb_fb
                    .emit_replacement(
                        idx..(idx + 1),
                        vec![SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Null),
                            pc_site,
                        }],
                    )
                    .map_err(|e| e.to_string())?;
                idx += 1;
            } else {
                let uid = *next_uid;
                *next_uid += 1;
                let cap_name = format!("__pui_fxcap_{uid}");
                let cap_bundle_loc = linker.bundle.alloc_local(
                    Some(&cap_name),
                    false,
                    false,
                    TsTypeHint::Unknown,
                )?;
                let tx_cap_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    cap_bundle_loc,
                    &cap_name,
                )?;
                let cb_cap_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    cb_fid,
                    cap_bundle_loc,
                    &cap_name,
                )?;

                pre_capture_ops.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                for fnm in &field_names {
                    let fc = ensure_ir_string_const(
                        &mut prog.modules[mod_id].tree.functions[fn_id],
                        JsString::try_from_utf8(fnm).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
                    pre_capture_ops.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(fc)),
                        pc_site: None,
                    });
                }
                pre_capture_ops.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutVarRef(tx_cap_cv)),
                    pc_site: None,
                });

                cb_fb
                    .emit_replacement(
                        idx..p,
                        vec![SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetVarRef(cb_cap_cv)),
                            pc_site: None,
                        }],
                    )
                    .map_err(|e| e.to_string())?;
                idx = p;
            }
        }
        cb_fb
            .finish(&mut prog.modules[mod_id].tree.functions[cb_fid])
            .map_err(|e| e.to_string())?;

        // Redirect `cb_fid.closure_variables[m_cv]` to a dummy `bundle_fn` local so `fn_id` has
        // zero closure capture of `Arg(0)`!
        let uid = *next_uid;
        *next_uid += 1;
        let dummy_name = format!("__pui_fxdummy_{uid}");
        let dummy_loc =
            linker
                .bundle
                .alloc_local(Some(&dummy_name), false, false, TsTypeHint::Unknown)?;
        let tx_dummy_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            dummy_loc,
            &dummy_name,
        )?;
        prog.modules[mod_id].tree.functions[cb_fid].closure_variables[usize::from(m_cv)].source =
            ClosureSource::ParentClosure(tx_dummy_cv);

        if !pre_capture_ops.is_empty() {
            fn_fb
                .emit_insert_before(cursor, pre_capture_ops, true)
                .map_err(|e| e.to_string())?;
        }
        let mc_op = clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
        fn_fb.copy_op(cursor, mc_op);
    }
    fn_fb
        .finish(&mut prog.modules[mod_id].tree.functions[fn_id])
        .map_err(|e| e.to_string())?;

    Ok(())
}

fn is_scalar_or_shared_focus_chain(
    layout: &ModelLayout,
    base_ty: &ModelType,
    fields: &[String],
) -> bool {
    if fields.is_empty() {
        return false;
    }
    if let Some(ty) = layout.resolve_field_chain(base_ty, fields) {
        return !ty.is_linear_heap();
    }
    if fields.last().map(String::as_str) == Some("length") {
        let prefix = &fields[..fields.len() - 1];
        let parent_ty = if prefix.is_empty() {
            Some(base_ty.clone())
        } else {
            layout.resolve_field_chain(base_ty, prefix)
        };
        return matches!(
            parent_ty,
            Some(ModelType::Array(_) | ModelType::String | ModelType::StringEnum(_))
        );
    }
    false
}

/// Decouple child arrow/function closures inside a read-only `Focus<S>` helper `(mod_id, fn_id)`
/// (such as `find(m.issues, (it) => it.id === m.selectedId)` or `inScope(m): (it) => ... m.view`)
/// when every `Param(0)` reference in the child closure projects to a scalar / `.length` / `Shared`
/// value (`!is_linear_heap()`), snapshotting those scalar values into local cells of `fn_id` right
/// before `MakeClosure` so `Param(0)` stays uncaptured (`borrow_args |= 1`, zero RC saturation).
fn decouple_focus_helper_child_closures_from_param0(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    fn_id: FunctionId,
    slice_ty: &ModelType,
) -> Result<(), String> {
    {
        let tree = &prog.modules[mod_id].tree;
        let func = &tree.functions[fn_id];
        let p0_name = func
            .parameters
            .first()
            .and_then(|n| *n)
            .map(|nid| tree.names.name(nid));
        let has_p0_local = p0_name.is_some_and(|pn| {
            func.bindings.iter().any(|b| {
                matches!(b.storage, BindingStorage::Local(_)) && tree.names.name(b.name) == pn
            })
        });
        if has_p0_local
            || func.ops.iter().any(|sop| {
                matches!(
                    sop.op,
                    IrOp::Bytecode(Instruction::PutArg(0) | Instruction::SetArg(0))
                )
            })
        {
            return Ok(());
        }
    }

    let ops_len = prog.modules[mod_id].tree.functions[fn_id].ops.len();
    let mut any_changed = false;
    let mut fn_fb = ForwardIrBuilder::new(ops_len);

    for cursor in 0..ops_len {
        let cb_fid_opt = {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            if let IrOp::MakeClosure(mc) = func.ops[cursor].op
                && let Some(IrConstant::Child(cfid)) = func.constants.get(mc as usize)
            {
                Some(*cfid)
            } else {
                None
            }
        };
        let Some(cb_fid) = cb_fid_opt else {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fn_fb.copy_op(cursor, op_copy);
            continue;
        };

        let m_cv_opt = prog.modules[mod_id].tree.functions[cb_fid]
            .closure_variables
            .iter()
            .position(|cv| matches!(cv.source, ClosureSource::ParentArgument(0)))
            .map(|i| i as u16);
        let Some(m_cv) = m_cv_opt else {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fn_fb.copy_op(cursor, op_copy);
            continue;
        };

        // Bail out if any nested grandchild closure relays `m_cv`.
        let relayed_by_grandchild =
            prog.modules[mod_id]
                .tree
                .functions
                .iter()
                .enumerate()
                .any(|(gfid, gfn)| {
                    if gfid == cb_fid || gfn.parent.map(|p| p.function) != Some(cb_fid) {
                        return false;
                    }
                    gfn.closure_variables.iter().any(
                        |gcv| matches!(gcv.source, ClosureSource::ParentClosure(c) if c == m_cv),
                    )
                });
        if relayed_by_grandchild {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fn_fb.copy_op(cursor, op_copy);
            continue;
        }

        // Verify every access to `m_cv` inside `cb_fid` is a scalar / `.length` / `Shared` read chain.
        let verified_sites: Option<Vec<(Range<usize>, Vec<String>)>> = (|| {
            let cb_func = &prog.modules[mod_id].tree.functions[cb_fid];
            let cb_ops = &cb_func.ops;
            let mut jump_targets = std::collections::BTreeSet::new();
            for sop in cb_ops {
                let mut tmp = clone_spanned_ir_op(sop);
                if let IrOp::Bytecode(ref mut insn) = tmp.op
                    && let Some(t) = instruction_jump_target_mut(insn)
                {
                    jump_targets.insert(*t as usize);
                }
            }

            let mut sites = Vec::new();
            let mut idx = 0usize;
            while idx < cb_ops.len() {
                match cb_ops[idx].op {
                    IrOp::Bytecode(
                        Instruction::PutVar(c)
                        | Instruction::PutVarInit(c)
                        | Instruction::PutVarRef(c)
                        | Instruction::InitializeVarRef(c)
                        | Instruction::SetVarRef(c)
                        | Instruction::PutVarRefCheck(c)
                        | Instruction::InitializeModuleImportCollision(c)
                        | Instruction::InitializeDerivedVarRef(c)
                        | Instruction::DeleteVar(c)
                        | Instruction::GlobalReference(c),
                    ) if c == m_cv => {
                        return None;
                    }
                    IrOp::Bytecode(Instruction::GetVar(c) | Instruction::GetVarUndef(c))
                        if c == m_cv =>
                    {
                        return None;
                    }
                    IrOp::Bytecode(Instruction::GetVarRef(c) | Instruction::GetVarRefCheck(c))
                        if c == m_cv =>
                    {
                        let mut fields = Vec::new();
                        let mut p = idx + 1;
                        while p < cb_ops.len() && !jump_targets.contains(&p) {
                            match cb_ops[p].op {
                                IrOp::UiMark(_) => p += 1,
                                IrOp::Bytecode(Instruction::GetField(kc)) => {
                                    let fnm = ir_const_string(cb_func, kc)?;
                                    fields.push(fnm);
                                    p += 1;
                                }
                                _ => break,
                            }
                        }
                        if !is_scalar_or_shared_focus_chain(layout, slice_ty, &fields) {
                            return None;
                        }
                        sites.push((idx..p, fields));
                        idx = p;
                        continue;
                    }
                    _ => {}
                }
                idx += 1;
            }
            Some(sites)
        })();

        let Some(sites) = verified_sites else {
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fn_fb.copy_op(cursor, op_copy);
            continue;
        };

        any_changed = true;
        if sites.is_empty() {
            // `m_cv` was unused in `cb_fid`: point it at a dummy local of `fn_id`.
            let dummy_loc = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let cv_entry = &mut prog.modules[mod_id].tree.functions[cb_fid].closure_variables
                [usize::from(m_cv)];
            cv_entry.source = ClosureSource::ParentLocal(dummy_loc);
            cv_entry.is_lexical = false;
            cv_entry.is_const = false;
            let op_copy =
                clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
            fn_fb.copy_op(cursor, op_copy);
            continue;
        }

        let mut unique_chains: Vec<Vec<String>> = Vec::new();
        for (_, ch) in &sites {
            if !unique_chains.contains(ch) {
                unique_chains.push(ch.clone());
            }
        }

        let mut chain_to_cb_cv: Vec<u16> = Vec::with_capacity(unique_chains.len());
        let mut pre_capture_ops: Vec<SpannedIrOp> = Vec::new();
        for (c_idx, chain) in unique_chains.iter().enumerate() {
            let snap_loc = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            pre_capture_ops.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for fnm in chain {
                let fc = ensure_ir_string_const(
                    &mut prog.modules[mod_id].tree.functions[fn_id],
                    JsString::try_from_utf8(fnm).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                pre_capture_ops.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(fc)),
                    pc_site: None,
                });
            }
            pre_capture_ops.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(snap_loc)),
                pc_site: None,
            });

            if c_idx == 0 {
                let cv_entry = &mut prog.modules[mod_id].tree.functions[cb_fid].closure_variables
                    [usize::from(m_cv)];
                cv_entry.source = ClosureSource::ParentLocal(snap_loc);
                cv_entry.is_lexical = false;
                cv_entry.is_const = false;
                cv_entry.kind = ClosureVariableKind::Normal;
                chain_to_cb_cv.push(m_cv);
            } else {
                let name_c = ensure_ir_string_const(
                    &mut prog.modules[mod_id].tree.functions[cb_fid],
                    JsString::try_from_utf8(&format!("__pui_fcap_{c_idx}"))
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                let new_cv = u16::try_from(
                    prog.modules[mod_id].tree.functions[cb_fid]
                        .closure_variables
                        .len(),
                )
                .map_err(|_| "closure variable overflow in Focus helper".to_owned())?;
                prog.modules[mod_id].tree.functions[cb_fid]
                    .closure_variables
                    .push(ClosureVariable {
                        source: ClosureSource::ParentLocal(snap_loc),
                        name: ClosureVariableName::Constant(name_c),
                        is_lexical: false,
                        is_const: false,
                        kind: ClosureVariableKind::Normal,
                    });
                chain_to_cb_cv.push(new_cv);
            }
        }

        let cb_len = prog.modules[mod_id].tree.functions[cb_fid].ops.len();
        let mut cb_fb = ForwardIrBuilder::new(cb_len);
        let mut site_iter = sites.into_iter().peekable();
        let mut idx = 0usize;
        while idx < cb_len {
            if let Some((range, _)) = site_iter.peek()
                && range.start == idx
            {
                let (range, chain) = site_iter.next().expect("peeked Some");
                let ch_pos = unique_chains
                    .iter()
                    .position(|c| c == &chain)
                    .expect("registered chain");
                let cap_cv = chain_to_cb_cv[ch_pos];
                let pc_site = prog.modules[mod_id].tree.functions[cb_fid].ops[range.start].pc_site;
                let end = range.end;
                cb_fb
                    .emit_replacement(
                        range,
                        vec![SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetVarRef(cap_cv)),
                            pc_site,
                        }],
                    )
                    .map_err(|e| e.to_string())?;
                idx = end;
            } else {
                let op_copy =
                    clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[cb_fid].ops[idx]);
                cb_fb.copy_op(idx, op_copy);
                idx += 1;
            }
        }
        cb_fb
            .finish(&mut prog.modules[mod_id].tree.functions[cb_fid])
            .map_err(|e| e.to_string())?;

        fn_fb
            .emit_insert_before(cursor, pre_capture_ops, true)
            .map_err(|e| e.to_string())?;
        let mc_op = clone_spanned_ir_op(&prog.modules[mod_id].tree.functions[fn_id].ops[cursor]);
        fn_fb.copy_op(cursor, mc_op);
    }

    if any_changed {
        fn_fb
            .finish(&mut prog.modules[mod_id].tree.functions[fn_id])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Specialize `encode(arg)`, `clone(arg)`, `decode<T>(arg)`, and `pack<T>(arg)` calls inside
/// `(mod_id, fn_id)` to the synthesized `TreeBorrow` / `PackedStruct`-constructing codecs!
fn rewrite_codec_intrinsics_in_fn(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    codecs: &SynthesizedCodecs,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    param0_slice_ty: Option<&ModelType>,
) -> Result<(), String> {
    let mut cursor = 0usize;
    while cursor < prog.modules[mod_id].tree.functions[fn_id].ops.len() {
        let ik_opt = {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            if let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                ops[cursor].op
                && let Some(ResolvedSymbol::Intrinsic(ik)) =
                    prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
                && matches!(
                    ik,
                    IntrinsicKind::Encode
                        | IntrinsicKind::Clone
                        | IntrinsicKind::Share
                        | IntrinsicKind::Decode
                        | IntrinsicKind::Pack
                )
            {
                Some(ik)
            } else {
                None
            }
        };
        let Some(ik) = ik_opt else {
            cursor += 1;
            continue;
        };

        let explicit_ty_opt = {
            let tree = &prog.modules[mod_id].tree;
            let ops = &tree.functions[fn_id].ops;
            if cursor + 1 < ops.len()
                && let IrOp::UiMark(mid) = ops[cursor + 1].op
                && let Some(UiMarkKind::CallTypeArgs(ta_idx)) = tree.ui_meta.marks.get(mid as usize)
            {
                layout
                    .call_site_codec_types
                    .get(&(mod_id, *ta_idx))
                    .cloned()
            } else {
                None
            }
        };

        let target_codec: Option<(String, u16)> = match ik {
            IntrinsicKind::Decode => explicit_ty_opt
                .as_ref()
                .and_then(|ty| codecs.decode_text_locals.get(ty).cloned()),
            IntrinsicKind::Pack => explicit_ty_opt
                .as_ref()
                .and_then(|ty| codecs.decode_val_locals.get(ty).cloned()),
            IntrinsicKind::Encode | IntrinsicKind::Clone | IntrinsicKind::Share => {
                let inferred_ty = explicit_ty_opt.or_else(|| {
                    let base_ty = param0_slice_ty?;
                    let func = &prog.modules[mod_id].tree.functions[fn_id];
                    let ops = &func.ops;
                    let arg_end = find_n_values_end_until(ops, cursor + 1, ops.len(), 1, |ae| {
                        ae < ops.len() && matches!(ops[ae].op, IrOp::Bytecode(Instruction::Call(1)))
                    })?;
                    let mut p = cursor + 1;
                    while p < arg_end && matches!(ops[p].op, IrOp::UiMark(_)) {
                        p += 1;
                    }
                    if p >= arg_end || !matches!(ops[p].op, IrOp::Bytecode(Instruction::GetArg(0)))
                    {
                        return None;
                    }
                    p += 1;
                    let mut cur_ty = base_ty.clone();
                    while p < arg_end {
                        match ops[p].op {
                            IrOp::UiMark(_) => p += 1,
                            IrOp::Bytecode(Instruction::GetField(kc)) => {
                                let fname = ir_const_string(func, kc)?;
                                cur_ty = layout.resolve_single_field(&cur_ty, &fname)?;
                                p += 1;
                            }
                            _ => {
                                let ie = find_n_values_end_until(ops, p, arg_end, 1, |end_p| {
                                    end_p < arg_end
                                        && matches!(
                                            ops[end_p].op,
                                            IrOp::Bytecode(Instruction::GetArrayEl)
                                        )
                                })?;
                                cur_ty = match cur_ty {
                                    ModelType::Array(inner) => *inner,
                                    _ => return None,
                                };
                                p = ie + 1;
                            }
                        }
                    }
                    Some(cur_ty)
                });
                inferred_ty.and_then(|ty| {
                    if ik == IntrinsicKind::Encode {
                        codecs.encode_locals.get(&ty).cloned()
                    } else if ik == IntrinsicKind::Share && !ty.is_linear_heap() {
                        None
                    } else {
                        codecs.clone_locals.get(&ty).cloned()
                    }
                })
            }
            _ => None,
        };

        if let Some((codec_name, codec_loc)) = target_codec {
            let codec_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                codec_loc,
                &codec_name,
            )?;
            prog.modules[mod_id].tree.functions[fn_id].ops[cursor].op =
                IrOp::Bytecode(Instruction::GetVarRef(codec_cv));
        }

        cursor += 1;
    }

    Ok(())
}

/// Find the end index `end_idx` starting at `start_idx` (where top-of-stack already holds `[old_val]` at height 1)
/// such that `<modify_ops>` leaves `[new_val]` at height 1 right before `Insert2|Insert3; PutField|PutArrayEl`!
fn find_compound_modify_end(
    ops: &[SpannedIrOp],
    start_idx: usize,
    expect_insert3: bool,
) -> Option<usize> {
    let mut furthest_jump = start_idx;
    let mut reach: BTreeMap<usize, i32> = BTreeMap::new();
    reach.insert(start_idx, 1);

    for idx in start_idx..ops.len() {
        let Some(&h) = reach.get(&idx) else {
            continue;
        };
        if h == 1 && furthest_jump <= idx {
            let matches_sink = if expect_insert3 {
                idx + 1 < ops.len()
                    && matches!(ops[idx].op, IrOp::Bytecode(Instruction::Insert3))
                    && matches!(ops[idx + 1].op, IrOp::Bytecode(Instruction::PutArrayEl))
            } else {
                idx + 1 < ops.len()
                    && matches!(ops[idx].op, IrOp::Bytecode(Instruction::Insert2))
                    && matches!(ops[idx + 1].op, IrOp::Bytecode(Instruction::PutField(_)))
            };
            if matches_sink {
                return Some(idx);
            }
        }
        match &ops[idx].op {
            IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_) => {
                reach.insert(idx + 1, h);
            }
            IrOp::PushConstant(_) | IrOp::MakeClosure(_) => {
                reach.insert(idx + 1, h + 1);
            }
            IrOp::TemplateCall {
                argument_count,
                method,
            } => {
                let pops = 1 + i32::from(*method) + (*argument_count as i32);
                let nh = h - pops + 1;
                if nh < 1 {
                    return None;
                }
                reach.insert(idx + 1, nh);
            }
            IrOp::Bytecode(insn) => {
                if matches!(
                    insn,
                    Instruction::Insert2
                        | Instruction::Insert3
                        | Instruction::Perm3
                        | Instruction::Perm4
                ) {
                    return None;
                }
                let (delta, jt) = simple_insn_stack_delta(insn)?;
                let nh = h + delta;
                if nh < 1 {
                    return None;
                }
                if let Some(t) = jt {
                    let tu = t as usize;
                    if tu < start_idx {
                        return None;
                    }
                    furthest_jump = furthest_jump.max(tu);
                    reach.insert(tu, nh);
                    if !matches!(insn, Instruction::Goto(_)) {
                        reach.insert(idx + 1, nh);
                    }
                } else {
                    reach.insert(idx + 1, nh);
                }
            }
            _ => return None,
        }
    }
    None
}

/// Instrument `buf[idx] = val;` where `buf` is a `ResolvedSymbol::Buffer(bidx)`: keep native `PutArrayEl`,
/// append dirty bit OR for `ModelPath::Buffer(buffer_id)`!
fn try_instrument_buffer_write_at(
    prog: &mut LinkedProgram,
    dirty: &DirtyAllocation,
    dirty_slots: &DirtyRuntimeSlots,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    cursor: usize,
) -> Result<Option<(usize, Vec<SpannedIrOp>)>, String> {
    let buf_id = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[cursor].op
        else {
            return Ok(None);
        };
        let Some(ResolvedSymbol::Buffer(bidx)) = prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
        else {
            return Ok(None);
        };
        prog.buffers[bidx].buffer_id
    };

    let stmt_end = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        if let Some(idx_end) = find_n_values_end_until(ops, cursor + 1, ops.len(), 1, |ie| {
            ie < ops.len() && matches!(ops[ie].op, IrOp::Bytecode(Instruction::GetArrayEl3))
        }) {
            if idx_end + 3 < ops.len()
                && matches!(
                    ops[idx_end + 1].op,
                    IrOp::Bytecode(Instruction::PostInc | Instruction::PostDec)
                )
                && matches!(ops[idx_end + 2].op, IrOp::Bytecode(Instruction::Perm4))
                && matches!(ops[idx_end + 3].op, IrOp::Bytecode(Instruction::PutArrayEl))
            {
                let drop_off = usize::from(
                    idx_end + 4 < ops.len()
                        && matches!(ops[idx_end + 4].op, IrOp::Bytecode(Instruction::Drop)),
                );
                idx_end + 4 + drop_off
            } else if let Some(mod_end) = find_compound_modify_end(ops, idx_end + 1, true) {
                let drop_off = usize::from(
                    mod_end + 2 < ops.len()
                        && matches!(ops[mod_end + 2].op, IrOp::Bytecode(Instruction::Drop)),
                );
                mod_end + 2 + drop_off
            } else {
                return Ok(None);
            }
        } else if let Some(val_end) = find_n_values_end_until(ops, cursor + 1, ops.len(), 2, |ve| {
            ve + 1 < ops.len()
                && matches!(ops[ve].op, IrOp::Bytecode(Instruction::Insert3))
                && matches!(ops[ve + 1].op, IrOp::Bytecode(Instruction::PutArrayEl))
        }) && split_balanced_arg_slices(ops, (cursor + 1)..val_end, 2).is_some()
        {
            let drop_off = usize::from(
                val_end + 2 < ops.len()
                    && matches!(ops[val_end + 2].op, IrOp::Bytecode(Instruction::Drop)),
            );
            val_end + 2 + drop_off
        } else {
            return Ok(None);
        }
    };

    let bpath = ModelPath::Buffer(buf_id);
    let mask = dirty
        .domains
        .get(dom_id)
        .map(|d| d.write_mask_for([&bpath]))
        .unwrap_or_default();
    let mut replacement = clone_relocated_ir_slice(
        &prog.modules[mod_id].tree.functions[fn_id].ops,
        cursor..stmt_end,
    );
    if !mask.is_zero() {
        append_dirty_mask_or_ir(
            prog,
            extra_closures,
            dirty_slots,
            mod_id,
            fn_id,
            dom_id,
            &mask,
            &mut replacement,
        )?;
    }
    Ok(Some((stmt_end, replacement)))
}

/// Rewrite `subTx(d[.f0...][idx?], arg1, ...)` into a `TreeUniqueInOut` lens call on `Arg(0)`!
fn try_rewrite_sub_tx_call_at(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    _summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    dirty_slots: &mut DirtyRuntimeSlots,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    tx_fn_locals: &[(String, u16)],
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    slice_ty: &ModelType,
    cursor: usize,
    shapes_emitted: &mut Vec<String>,
) -> Result<Option<(usize, Vec<SpannedIrOp>)>, String> {
    let sub_tx_idx = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[cursor].op
        else {
            return Ok(None);
        };
        let Some(ResolvedSymbol::Tx(tidx)) = prog.resolve_fn_closure_symbol(mod_id, fn_id, cv)
        else {
            return Ok(None);
        };
        tidx
    };

    // Match `GetVarRef(tx_cv); <arg0..arg_{argc-1}>; Call(argc); Drop` where `arg0` starts with `GetArg(0)`
    let (call_end, argc, arg_ranges) = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        if cursor + 2 >= ops.len()
            || !matches!(ops[cursor + 1].op, IrOp::Bytecode(Instruction::GetArg(0)))
        {
            return Ok(None);
        }
        // Scan forward for matching `Call(argc); Drop`
        let mut found = None;
        for end_cand in (cursor + 2)..ops.len().saturating_sub(1) {
            if let IrOp::Bytecode(Instruction::Call(argc_u16)) = ops[end_cand].op
                && argc_u16 >= 1
                && matches!(ops[end_cand + 1].op, IrOp::Bytecode(Instruction::Drop))
                && let Some(ranges) =
                    split_balanced_arg_slices(ops, (cursor + 1)..end_cand, usize::from(argc_u16))
            {
                found = Some((end_cand + 2, usize::from(argc_u16), ranges));
                break;
            }
        }
        let Some(f) = found else {
            return Ok(None);
        };
        f
    };

    // Parse `arg_ranges[0]`: `GetArg(0); GetField(f0)...; [idx_expr; GetArrayEl]`
    let (field_chain, arr_idx_range) = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let r0 = &arg_ranges[0];
        let mut p = r0.start + 1; // skip `GetArg(0)`
        let mut chain = Vec::new();
        while p < r0.end {
            if let IrOp::Bytecode(Instruction::GetField(kc)) = func.ops[p].op
                && let Some(fname) = ir_const_string(func, kc)
            {
                chain.push(fname);
                p += 1;
            } else {
                break;
            }
        }
        if p == r0.end {
            (chain, None)
        } else if matches!(
            func.ops[r0.end - 1].op,
            IrOp::Bytecode(Instruction::GetArrayEl)
        ) {
            (chain, Some(p..(r0.end - 1)))
        } else {
            return Ok(None);
        }
    };

    let (sub_tx_name, sub_tx_loc) = tx_fn_locals[sub_tx_idx].clone();
    let (sub_has_fx, _, _) = classify_tx_parameters(prog, layout, &prog.txs[sub_tx_idx]);
    let extra_user_argc = argc - 1;
    let total_extra_hints: Vec<TsTypeHint> =
        vec![TsTypeHint::Unknown; extra_user_argc + usize::from(sub_has_fx)];

    let tx_span = prog.txs[sub_tx_idx].span;
    let (wrapper_name, wrapper_loc, takes_idx) = if arr_idx_range.is_some() {
        // Wrap `(arr, idx, u1..uK, [fx]) => arr.with(idx, sub_tx(arr[idx], u1..uK, [fx]))`
        let arr_ty = layout
            .resolve_field_chain(slice_ty, &field_chain)
            .unwrap_or_else(|| ModelType::Array(Box::new(ModelType::PermissivePlain)));
        let arr_hint = layout.ts_hint_for(&arr_ty);
        let uid = cache.next_uid;
        cache.next_uid += 1;
        let aw_name = format!("$x{uid}");
        let mut ab = StackFnBuilder::new(Some(&aw_name));
        ab.add_param("arr", arr_hint)?;
        ab.add_param("idx", TsTypeHint::Number)?;
        for i in 0..total_extra_hints.len() {
            ab.add_param(&format!("a{i}"), TsTypeHint::Unknown)?;
        }
        ab.set_return_hint(arr_hint);
        let st_cv = ab.capture_parent_local(sub_tx_loc, &sub_tx_name, false, false)?;
        let n_extra = total_extra_hints.len();
        ab.emit_reuse_array_with(
            |b2| {
                b2.emit(Instruction::GetArg(0));
                Ok(())
            },
            |b2| {
                b2.emit(Instruction::GetArg(1));
                Ok(())
            },
            |b2| {
                b2.emit(Instruction::GetVarRef(st_cv));
                b2.emit(Instruction::GetArg(0));
                b2.emit(Instruction::GetArg(1));
                b2.emit(Instruction::GetArrayEl);
                for i in 0..n_extra {
                    b2.emit(Instruction::GetArg((2 + i) as u16));
                }
                b2.emit(Instruction::Call((1 + n_extra) as u16));
                Ok(())
            },
        )?;
        ab.emit(Instruction::Return);
        let aw_uf = ab.finish("__pui_tx.ts", cache.schemas.clone())?;
        let (aw_reg_name, aw_reg_loc) = cache.register_fn(aw_name, aw_uf, mod_id, tx_span, true)?;

        let mut hints_with_idx = vec![TsTypeHint::Number];
        hints_with_idx.extend(total_extra_hints);
        let (wn, wl) = cache.wrap_updater_along_struct_chain(
            slice_ty,
            &field_chain,
            &aw_reg_name,
            aw_reg_loc,
            &hints_with_idx,
            mod_id,
            tx_span,
        )?;
        (wn, wl, true)
    } else {
        let (wn, wl) = cache.wrap_updater_along_struct_chain(
            slice_ty,
            &field_chain,
            &sub_tx_name,
            sub_tx_loc,
            &total_extra_hints,
            mod_id,
            tx_span,
        )?;
        (wn, wl, false)
    };

    // Build replacement IR: evaluate `[idx]`, `arg1..argK` into temp locals first, then `CallLinear(wrapper)` -> `PutArg(0)`
    let mut replacement = Vec::new();
    let idx_tmp = if let Some(irange) = arr_idx_range {
        let t = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
        push_relocated_slice(
            &mut replacement,
            &prog.modules[mod_id].tree.functions[fn_id].ops,
            irange,
        );
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutLocal(t)),
            pc_site: None,
        });
        Some(t)
    } else {
        None
    };

    let mut arg_tmps = Vec::with_capacity(extra_user_argc);
    for ar in arg_ranges.iter().skip(1) {
        let t = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
        push_relocated_slice(
            &mut replacement,
            &prog.modules[mod_id].tree.functions[fn_id].ops,
            ar.clone(),
        );
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutLocal(t)),
            pc_site: None,
        });
        arg_tmps.push(t);
    }

    let wrap_cv = bind_bundle_local_in_module_fn(
        prog,
        extra_closures,
        mod_id,
        fn_id,
        wrapper_loc,
        &wrapper_name,
    )?;
    replacement.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetVarRef(wrap_cv)),
        pc_site: None,
    });
    replacement.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetArg(0)),
        pc_site: None,
    });
    let mut call_argc = 1u16;
    if let Some(itmp) = idx_tmp {
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(itmp)),
            pc_site: None,
        });
        call_argc += 1;
    }
    for &at in &arg_tmps {
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(at)),
            pc_site: None,
        });
        call_argc += 1;
    }
    if sub_has_fx {
        // Forward caller's trailing `fx` arg if caller has `fx`, else `Undefined`
        let caller_params = prog.modules[mod_id].tree.functions[fn_id].parameters.len();
        if caller_params >= 2 {
            replacement.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg((caller_params - 1) as u16)),
                pc_site: None,
            });
        } else {
            replacement.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Undefined),
                pc_site: None,
            });
        }
        call_argc += 1;
    }
    replacement.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::Call(call_argc)),
        pc_site: None,
    });
    replacement.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::PutArg(0)),
        pc_site: None,
    });

    // Mark parent dirty bits + dirty row notification if `takes_idx`
    let wpath = if takes_idx {
        ModelPath::ArrayElements(field_chain.clone())
    } else {
        ModelPath::Field(field_chain.clone())
    };
    let mask = dirty
        .domains
        .get(dom_id)
        .map(|d| d.write_mask_for([&wpath]))
        .unwrap_or_default();
    append_dirty_mask_or_ir(
        prog,
        extra_closures,
        dirty_slots,
        mod_id,
        fn_id,
        dom_id,
        &mask,
        &mut replacement,
    )?;

    if let Some(itmp) = idx_tmp
        && dom_id == 0
    {
        let (_, regs_loc) = dirty_slots.ensure_array_path_regions(&field_chain, cache.linker)?;
        let notify_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            dirty_slots.notify_dirty_row_local,
            "__pui_notify_dirty_row",
        )?;
        let regs_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            regs_loc,
            "__pui_arr_regs",
        )?;
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(notify_cv)),
            pc_site: None,
        });
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(regs_cv)),
            pc_site: None,
        });
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(itmp)),
            pc_site: None,
        });
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(2)),
            pc_site: None,
        });
        replacement.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Drop),
            pc_site: None,
        });
    }

    shapes_emitted.push(format!("compose:{sub_tx_name}"));
    Ok(Some((call_end, replacement)))
}

/// Match and rewrite any mutation starting with `GetArg(0)` at `cursor`:
/// - `d.f0...fk = rhs` / `+=` / `++`
/// - `d.f0...a[idx] = rhs` / `+=` / `++`
/// - `d.f0...a[idx].g0...gk = rhs` / `+=` / `++`
/// - `d.f0...a.<linearMethod>(...)`
fn try_rewrite_draft_mutation_at(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    codecs: &SynthesizedCodecs,
    dirty_slots: &mut DirtyRuntimeSlots,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    slice_ty: &ModelType,
    cursor: usize,
    shapes_emitted: &mut Vec<String>,
) -> Result<Option<(usize, Vec<SpannedIrOp>)>, String> {
    let span = prog.modules[mod_id].tree.functions[fn_id].source.span;

    // Parse leading `GetArg(0); GetField(c_0); ...; GetField(c_{m-1})`
    let (after_prefix, prefix_keys, prefix_names) = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let mut p = cursor + 1;
        let mut keys = Vec::new();
        let mut names = Vec::new();
        while p < func.ops.len() {
            if let IrOp::Bytecode(Instruction::GetField(kc)) = func.ops[p].op
                && let Some(fname) = ir_const_string(func, kc)
            {
                keys.push(kc);
                names.push(fname);
                p += 1;
            } else {
                break;
            }
        }
        (p, keys, names)
    };

    // Guard against matching the `else` branch of a ternary/short-circuit expression like `(c ? m.a : m.b).val = 5`!
    {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        if has_external_jump_into(ops, cursor..(after_prefix + 1).min(ops.len())) {
            return Ok(None);
        }
    }

    // ---- Case A: `GetField2(last_c)` right after `prefix` -> either compound/postfix field write OR `DraftArray` method call! ----
    let gf2_opt = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        if after_prefix < func.ops.len()
            && let IrOp::Bytecode(Instruction::GetField2(kc)) = func.ops[after_prefix].op
            && let Some(fname) = ir_const_string(func, kc)
        {
            Some((kc, fname))
        } else {
            None
        }
    };

    if let Some((last_kc, last_name)) = gf2_opt {
        // Subcase A1: Postfix `d.f++` / `d.f--`: `GetField2(last_kc); PostInc|PostDec; Perm3; PutField(last_kc); Drop`
        let postfix_delta = {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            if after_prefix + 3 < ops.len()
                && matches!(ops[after_prefix + 2].op, IrOp::Bytecode(Instruction::Perm3))
                && matches!(ops[after_prefix + 3].op, IrOp::Bytecode(Instruction::PutField(k)) if k == last_kc)
            {
                match ops[after_prefix + 1].op {
                    IrOp::Bytecode(Instruction::PostInc) => Some(Instruction::Inc),
                    IrOp::Bytecode(Instruction::PostDec) => Some(Instruction::Dec),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(inc_or_dec) = postfix_delta {
            let has_drop = {
                let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
                after_prefix + 4 < ops.len()
                    && matches!(ops[after_prefix + 4].op, IrOp::Bytecode(Instruction::Drop))
            };
            let stmt_end = after_prefix + 4 + usize::from(has_drop);
            let mut full_chain = prefix_names;
            full_chain.push(last_name);
            let (upd_name, upd_loc) =
                cache.ensure_path_setter(slice_ty, &full_chain, mod_id, span)?;

            let tmp_old = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let tmp_new = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let upd_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                upd_loc,
                &upd_name,
            )?;

            let mut rep = Vec::new();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in &prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(last_kc)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Plus),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::SetLocal(tmp_old)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(inc_or_dec),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_new)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(tmp_new)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(2)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });

            let wpath = ModelPath::Field(full_chain);
            let mask = dirty
                .domains
                .get(dom_id)
                .map(|d| d.write_mask_for([&wpath]))
                .unwrap_or_default();
            append_dirty_mask_or_ir(
                prog,
                extra_closures,
                dirty_slots,
                mod_id,
                fn_id,
                dom_id,
                &mask,
                &mut rep,
            )?;
            if !has_drop {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_old)),
                    pc_site: None,
                });
            }
            shapes_emitted.push(format!("field-set:{upd_name}"));
            return Ok(Some((stmt_end, rep)));
        }

        // Subcase A2: Compound `d.f += rhs` / `++d.f`: `GetField2(last_kc); <modify_ops>; Insert2; PutField(last_kc); [Drop]`
        let compound_end = {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            find_compound_modify_end(ops, after_prefix + 1, false).filter(|&mend| {
                matches!(ops[mend + 1].op, IrOp::Bytecode(Instruction::PutField(k)) if k == last_kc)
            })
        };
        if let Some(mod_end) = compound_end {
            let has_drop = {
                let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
                mod_end + 2 < ops.len()
                    && matches!(ops[mod_end + 2].op, IrOp::Bytecode(Instruction::Drop))
            };
            let stmt_end = mod_end + 2 + usize::from(has_drop);
            let mut full_chain = prefix_names;
            full_chain.push(last_name);
            let (upd_name, upd_loc) =
                cache.ensure_path_setter(slice_ty, &full_chain, mod_id, span)?;
            let tmp_new = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let upd_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                upd_loc,
                &upd_name,
            )?;

            let mut rep = Vec::new();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in &prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(last_kc)),
                pc_site: None,
            });
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                (after_prefix + 1)..mod_end,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_new)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(tmp_new)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(2)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });

            let wpath = ModelPath::Field(full_chain);
            let mask = dirty
                .domains
                .get(dom_id)
                .map(|d| d.write_mask_for([&wpath]))
                .unwrap_or_default();
            append_dirty_mask_or_ir(
                prog,
                extra_closures,
                dirty_slots,
                mod_id,
                fn_id,
                dom_id,
                &mask,
                &mut rep,
            )?;
            if !has_drop {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(tmp_new)),
                    pc_site: None,
                });
            }
            shapes_emitted.push(format!("field-compound:{upd_name}"));
            return Ok(Some((stmt_end, rep)));
        }

        // Subcase A3: Linear `DraftArray` method call on `d.f0...a.<last_name>(...args)`!
        if matches!(
            last_name.as_str(),
            "push"
                | "pop"
                | "shift"
                | "unshift"
                | "splice"
                | "clear"
                | "truncate"
                | "insert"
                | "removeAt"
                | "removeWhere"
                | "swap"
                | "move"
                | "reverse"
                | "sortBy"
        ) && let Some(next_c) = try_rewrite_draft_array_method(
            prog,
            layout,
            dirty,
            codecs,
            dirty_slots,
            cache,
            extra_closures,
            mod_id,
            fn_id,
            dom_id,
            slice_ty,
            cursor,
            after_prefix,
            &prefix_keys,
            &prefix_names,
            &last_name,
            shapes_emitted,
        )? {
            return Ok(Some(next_c));
        }
    }

    // ---- Case B: Simple field assignment `d.f0...fk = rhs;` (`<prefix>; <rhs>; Insert2; PutField(last_kc); [Drop]`) ----
    let simple_field_put = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        find_n_values_end_until(&func.ops, after_prefix, func.ops.len(), 1, |re| {
            re + 1 < func.ops.len()
                && matches!(func.ops[re].op, IrOp::Bytecode(Instruction::Insert2))
                && matches!(
                    func.ops[re + 1].op,
                    IrOp::Bytecode(Instruction::PutField(_))
                )
        })
        .and_then(|rhs_end| {
            if let IrOp::Bytecode(Instruction::PutField(kc)) = func.ops[rhs_end + 1].op
                && let Some(fname) = ir_const_string(func, kc)
            {
                Some((rhs_end, fname))
            } else {
                None
            }
        })
    };
    if let Some((rhs_end, last_name)) = simple_field_put {
        let has_drop = {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            rhs_end + 2 < ops.len()
                && matches!(ops[rhs_end + 2].op, IrOp::Bytecode(Instruction::Drop))
        };
        let stmt_end = rhs_end + 2 + usize::from(has_drop);
        let mut full_chain = prefix_names;
        full_chain.push(last_name);
        let (upd_name, upd_loc) = cache.ensure_path_setter(slice_ty, &full_chain, mod_id, span)?;
        let tmp_val = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
        let upd_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            upd_loc,
            &upd_name,
        )?;

        let mut rep = Vec::new();
        push_relocated_slice(
            &mut rep,
            &prog.modules[mod_id].tree.functions[fn_id].ops,
            after_prefix..rhs_end,
        );
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArg(0)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(tmp_val)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(2)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutArg(0)),
            pc_site: None,
        });

        let wpath = ModelPath::Field(full_chain);
        let mask = dirty
            .domains
            .get(dom_id)
            .map(|d| d.write_mask_for([&wpath]))
            .unwrap_or_default();
        append_dirty_mask_or_ir(
            prog,
            extra_closures,
            dirty_slots,
            mod_id,
            fn_id,
            dom_id,
            &mask,
            &mut rep,
        )?;
        if !has_drop {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(tmp_val)),
                pc_site: None,
            });
        }

        shapes_emitted.push(format!("field-set:{upd_name}"));
        return Ok(Some((stmt_end, rep)));
    }

    // ---- Case C: Indexed array element / element-field mutation `d.f0...a[idx]...` ----
    let arr_ty_opt = layout.resolve_field_chain(slice_ty, &prefix_names);
    if matches!(arr_ty_opt, Some(ModelType::Array(_) | ModelType::Shared))
        && let Some(next_c) = try_rewrite_array_index_mutation(
            prog,
            layout,
            dirty,
            codecs,
            dirty_slots,
            cache,
            extra_closures,
            mod_id,
            fn_id,
            dom_id,
            slice_ty,
            cursor,
            after_prefix,
            &prefix_keys,
            &prefix_names,
            shapes_emitted,
        )?
    {
        return Ok(Some(next_c));
    }

    Ok(None)
}

fn try_rewrite_draft_array_method(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    codecs: &SynthesizedCodecs,
    dirty_slots: &mut DirtyRuntimeSlots,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    slice_ty: &ModelType,
    _cursor: usize,
    gf2_idx: usize,
    prefix_keys: &[u32],
    prefix_names: &[String],
    method_name: &str,
    shapes_emitted: &mut Vec<String>,
) -> Result<Option<(usize, Vec<SpannedIrOp>)>, String> {
    let span = prog.modules[mod_id].tree.functions[fn_id].source.span;

    // Find matching `CallMethod(argc)` after `gf2_idx + 1`
    let (call_pc, argc, arg_ranges, is_dropped) = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        let mut found = None;
        for cand in (gf2_idx + 1)..ops.len() {
            if let IrOp::Bytecode(Instruction::CallMethod(argc_u16)) = ops[cand].op {
                let ac = usize::from(argc_u16);
                if let Some(ranges) = split_balanced_arg_slices(ops, (gf2_idx + 1)..cand, ac) {
                    let dropped = cand + 1 < ops.len()
                        && matches!(ops[cand + 1].op, IrOp::Bytecode(Instruction::Drop));
                    found = Some((cand, ac, ranges, dropped));
                    break;
                }
            }
        }
        let Some(f) = found else {
            return Ok(None);
        };
        f
    };
    let stmt_end = call_pc + 1 + usize::from(is_dropped);

    // Check if `removeWhere` or `sortBy` passes an inline arrow `(t, [idx]) => ...` so we can
    // inline it directly in `fn_id` with zero closure allocation and zero `SubtreeEscape`!
    let inline_callback_fid = if matches!(method_name, "removeWhere" | "sortBy") && argc == 1 {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ar = &arg_ranges[0];
        let non_noop: Vec<&IrOp> = func.ops[ar.clone()]
            .iter()
            .map(|s| &s.op)
            .filter(|op| {
                !matches!(
                    op,
                    IrOp::UiMark(_)
                        | IrOp::EnterScope(_)
                        | IrOp::LeaveScope(_)
                        | IrOp::Bytecode(Instruction::SetName(_) | Instruction::SetNameComputed)
                )
            })
            .collect();
        if non_noop.len() == 1
            && let IrOp::MakeClosure(mc) = *non_noop[0]
            && let Some(IrConstant::Child(pfid)) = func.constants.get(mc as usize)
        {
            Some(*pfid)
        } else {
            None
        }
    } else {
        None
    };

    // Evaluate all arguments into scratch locals FIRST (skipping inline `removeWhere` / `sortBy` arrow)
    let mut rep = Vec::new();
    let mut arg_tmps = Vec::with_capacity(argc);
    if inline_callback_fid.is_none() {
        for ar in &arg_ranges {
            let t = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                ar.clone(),
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(t)),
                pc_site: None,
            });
            arg_tmps.push(t);
        }
    }

    // If `!is_dropped` on `pop`, `shift`, `removeAt`, grab return value into `ret_tmp` before mutating!
    // When the element type is a linear heap struct/array, borrow-clone it via `codecs.clone_locals`
    // (`TreeBorrow` -> fresh `rc == 1` `PackedStruct`) before `REMOVE_AT`/`POP` eagerly frees the old
    // slot, avoiding any `EscapeReg` / `PUI801` `SubtreeEscape` and preserving single-owner `I1`!
    let mut ret_tmp = if !is_dropped && matches!(method_name, "pop" | "shift" | "removeAt") {
        let rt = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
        let elem_clone_opt =
            layout
                .resolve_field_chain(slice_ty, prefix_names)
                .and_then(|t| match t {
                    ModelType::Array(inner) if inner.is_linear_heap() => {
                        codecs.clone_locals.get(inner.as_ref()).cloned()
                    }
                    _ => None,
                });
        if let Some((clone_name, clone_loc)) = elem_clone_opt {
            let clone_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                clone_loc,
                &clone_name,
            )?;
            let idx_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let len_c = ensure_ir_string_const(
                &mut prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("length"),
            )
            .map_err(|e| e.to_string())?;
            match method_name {
                "pop" => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArg(0)),
                        pc_site: None,
                    });
                    for &kc in prefix_keys {
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetField(kc)),
                            pc_site: None,
                        });
                    }
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(len_c)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(1)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Sub),
                        pc_site: None,
                    });
                }
                "shift" => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(0)),
                        pc_site: None,
                    });
                }
                "removeAt" => {
                    if arg_tmps.is_empty() {
                        return Ok(None);
                    }
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                        pc_site: None,
                    });
                }
                _ => unreachable!(),
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(idx_tmp)),
                pc_site: None,
            });

            // Default `rt = undefined`; if `0 <= idx_tmp && idx_tmp < arr.length`, `rt = clone_cv(arr[idx_tmp])`.
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Undefined),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Gte),
                pc_site: None,
            });
            let skip_jf1 = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(len_c)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Lt),
                pc_site: None,
            });
            let skip_jf2 = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(clone_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                pc_site: None,
            });
            let after_clone = rep.len() as u32;
            rep[skip_jf1].op = IrOp::Bytecode(Instruction::IfFalse(after_clone));
            rep[skip_jf2].op = IrOp::Bytecode(Instruction::IfFalse(after_clone));
        } else {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            match method_name {
                "pop" => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArg(0)),
                        pc_site: None,
                    });
                    for &kc in prefix_keys {
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetField(kc)),
                            pc_site: None,
                        });
                    }
                    let len_c = ensure_ir_string_const(
                        &mut prog.modules[mod_id].tree.functions[fn_id],
                        JsString::from_static("length"),
                    )
                    .map_err(|e| e.to_string())?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(len_c)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(1)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Sub),
                        pc_site: None,
                    });
                }
                "shift" => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(0)),
                        pc_site: None,
                    });
                }
                "removeAt" => {
                    if arg_tmps.is_empty() {
                        return Ok(None);
                    }
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                        pc_site: None,
                    });
                }
                _ => unreachable!(),
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                pc_site: None,
            });
        }
        Some(rt)
    } else {
        None
    };

    // Emit the `E4` `ReuseArrayOp` updater call(s)
    match method_name {
        "push" | "unshift" => {
            let (upd_name, upd_loc) =
                cache.ensure_nested_array_op(slice_ty, prefix_names, method_name, mod_id, span)?;
            let upd_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                upd_loc,
                &upd_name,
            )?;
            let ordered_args: Vec<u16> = if method_name == "unshift" {
                arg_tmps.iter().copied().rev().collect()
            } else {
                arg_tmps.clone()
            };
            for at in ordered_args {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(at)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(2)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
            }
            if !is_dropped {
                let len_c = ensure_ir_string_const(
                    &mut prog.modules[mod_id].tree.functions[fn_id],
                    JsString::from_static("length"),
                )
                .map_err(|e| e.to_string())?;
                let rt = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                for &kc in prefix_keys {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(kc)),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(len_c)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                    pc_site: None,
                });
                ret_tmp = Some(rt);
            }
            shapes_emitted.push(format!("array-{method_name}:{upd_name}"));
        }
        "pop" | "shift" | "clear" | "reverse" => {
            let (upd_name, upd_loc) =
                cache.ensure_nested_array_op(slice_ty, prefix_names, method_name, mod_id, span)?;
            let upd_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                upd_loc,
                &upd_name,
            )?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });
            shapes_emitted.push(format!("array-{method_name}:{upd_name}"));
        }
        "removeWhere" if inline_callback_fid.is_some() => {
            let pred_fid = inline_callback_fid.expect("checked Some");
            let (rem_name, rem_loc) =
                cache.ensure_nested_array_op(slice_ty, prefix_names, "removeAt", mod_id, span)?;
            let rem_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                rem_loc,
                &rem_name,
            )?;
            let i_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let pred_res_tmp =
                alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let removed_cnt_tmp = if !is_dropped {
                let c = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(c)),
                    pc_site: None,
                });
                ret_tmp = Some(c);
                Some(c)
            } else {
                None
            };

            let len_c = ensure_ir_string_const(
                &mut prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("length"),
            )
            .map_err(|e| e.to_string())?;

            // `i_tmp = d.f0...arr.length - 1`
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(len_c)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Sub),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                pc_site: None,
            });

            let top_pos = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Gte),
                pc_site: None,
            });
            let exit_jf_pos = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            // Inline `pred_fid` body with `param 0` -> `d.f0...arr[i_tmp]` and `param 1` -> `i_tmp`!
            inline_remove_where_predicate_ops(
                prog,
                mod_id,
                fn_id,
                pred_fid,
                prefix_keys,
                None,
                i_tmp,
                pred_res_tmp,
                &mut rep,
            )?;

            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(pred_res_tmp)),
                pc_site: None,
            });
            let keep_jf_pos = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(rem_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(2)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });
            if let Some(rcnt) = removed_cnt_tmp {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(rcnt)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(1)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Add),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(rcnt)),
                    pc_site: None,
                });
            }

            let keep_pos = rep.len();
            rep[keep_jf_pos].op = IrOp::Bytecode(Instruction::IfFalse(keep_pos as u32));
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Sub),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Goto(top_pos as u32)),
                pc_site: None,
            });
            let end_pos = rep.len();
            rep[exit_jf_pos].op = IrOp::Bytecode(Instruction::IfFalse(end_pos as u32));
            shapes_emitted.push(format!("array-removeWhere-inline:{rem_name}"));
        }
        "sortBy" => {
            if inline_callback_fid.is_none() && arg_tmps.is_empty() {
                return Ok(None);
            }
            let (swap_name, swap_loc) =
                cache.ensure_nested_array_op(slice_ty, prefix_names, "swap", mod_id, span)?;
            let swap_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                swap_loc,
                &swap_name,
            )?;
            let len_c = ensure_ir_string_const(
                &mut prog.modules[mod_id].tree.functions[fn_id],
                JsString::from_static("length"),
            )
            .map_err(|e| e.to_string())?;
            let len_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let keys_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let i_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let j_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let key_res_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
            let ktmp_loc = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;

            // `len_tmp = d.f0...arr.length`
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(len_c)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(len_tmp)),
                pc_site: None,
            });

            // If `len_tmp <= 1`, nothing to sort.
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Gt),
                pc_site: None,
            });
            let skip_sort_jf = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            // `keys_tmp = []; for (i = 0; i < len; i++) keys[i] = keyFn(arr[i]);`
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::ArrayFrom(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                pc_site: None,
            });
            let k_top = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Lt),
                pc_site: None,
            });
            let k_exit_jf = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            if let Some(key_fid) = inline_callback_fid {
                inline_remove_where_predicate_ops(
                    prog,
                    mod_id,
                    fn_id,
                    key_fid,
                    prefix_keys,
                    None,
                    i_tmp,
                    key_res_tmp,
                    &mut rep,
                )?;
            } else {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                for &kc in prefix_keys {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(kc)),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArrayEl),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(1)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(key_res_tmp)),
                    pc_site: None,
                });
            }

            // `keys_tmp[i_tmp] = key_res_tmp`
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(key_res_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Add),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Goto(k_top as u32)),
                pc_site: None,
            });

            // Stable in-place adjacent-swap insertion sort via linear `swap_cv(d, j, j + 1)`:
            //   for (i = 1; i < len; i++) {
            //     for (j = i - 1; j >= 0 && keys[j] > keys[j + 1]; j--) {
            //       swap(keys[j], keys[j + 1]);
            //       d = swap_cv(d, j, j + 1);
            //     }
            //   }
            let o_init = rep.len();
            rep[k_exit_jf].op = IrOp::Bytecode(Instruction::IfFalse(o_init as u32));
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                pc_site: None,
            });
            let o_top = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Lt),
                pc_site: None,
            });
            let o_exit_jf = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Sub),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(j_tmp)),
                pc_site: None,
            });

            let w_top = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Gte),
                pc_site: None,
            });
            let w_exit_jf1 = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            // keys[j] > keys[j + 1]
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Add),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Gt),
                pc_site: None,
            });
            let w_exit_jf2 = rep.len();
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::IfFalse(0)),
                pc_site: None,
            });

            // ktmp = keys[j]; keys[j] = keys[j + 1]; keys[j + 1] = ktmp;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(ktmp_loc)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Add),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(keys_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Add),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(ktmp_loc)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArrayEl),
                pc_site: None,
            });

            // d = swap_cv(d, j, j + 1)
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(swap_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Add),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(3)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });

            // j--
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Sub),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(j_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Goto(w_top as u32)),
                pc_site: None,
            });

            let w_done = rep.len();
            rep[w_exit_jf1].op = IrOp::Bytecode(Instruction::IfFalse(w_done as u32));
            rep[w_exit_jf2].op = IrOp::Bytecode(Instruction::IfFalse(w_done as u32));

            // i++
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(1)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Add),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Goto(o_top as u32)),
                pc_site: None,
            });

            let sort_done = rep.len();
            rep[skip_sort_jf].op = IrOp::Bytecode(Instruction::IfFalse(sort_done as u32));
            rep[o_exit_jf].op = IrOp::Bytecode(Instruction::IfFalse(sort_done as u32));
            shapes_emitted.push(format!("array-sortBy-inline:{swap_name}"));
        }
        "truncate" | "removeAt" | "removeWhere" => {
            if arg_tmps.is_empty() {
                return Ok(None);
            }
            let (upd_name, upd_loc) =
                cache.ensure_nested_array_op(slice_ty, prefix_names, method_name, mod_id, span)?;
            let upd_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                upd_loc,
                &upd_name,
            )?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(2)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });
            shapes_emitted.push(format!("array-{method_name}:{upd_name}"));
        }
        "insert" | "swap" | "move" => {
            if arg_tmps.len() < 2 {
                return Ok(None);
            }
            let (upd_name, upd_loc) =
                cache.ensure_nested_array_op(slice_ty, prefix_names, method_name, mod_id, span)?;
            let upd_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                upd_loc,
                &upd_name,
            )?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[1])),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(3)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutArg(0)),
                pc_site: None,
            });
            shapes_emitted.push(format!("array-{method_name}:{upd_name}"));
        }
        "splice" => {
            // Exact ES `Array.prototype.splice(start, deleteCount?, ...items)` clamping + return value!
            if arg_tmps.is_empty() {
                if !is_dropped {
                    let rt = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::ArrayFrom(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                        pc_site: None,
                    });
                    ret_tmp = Some(rt);
                }
                shapes_emitted.push("array-splice:noop".to_owned());
            } else {
                let (rem_name, rem_loc) = cache.ensure_nested_array_op(
                    slice_ty,
                    prefix_names,
                    "removeAt",
                    mod_id,
                    span,
                )?;
                let rem_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    rem_loc,
                    &rem_name,
                )?;
                let len_c = ensure_ir_string_const(
                    &mut prog.modules[mod_id].tree.functions[fn_id],
                    JsString::from_static("length"),
                )
                .map_err(|e| e.to_string())?;
                let len_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let start_tmp =
                    alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let max_del_tmp =
                    alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let del_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let cnt_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let removed_tmp = if !is_dropped {
                    let rt = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::ArrayFrom(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                        pc_site: None,
                    });
                    ret_tmp = Some(rt);
                    Some(rt)
                } else {
                    None
                };

                // `len_tmp = d.f0...arr.length`
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                for &kc in prefix_keys {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(kc)),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(len_c)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(len_tmp)),
                    pc_site: None,
                });

                // Compute `start_tmp = actualStart` in `0..=len_tmp` using exact ES
                // `ToIntegerOrInfinity(raw)` semantics (so e.g. `-0.5` truncates to `0`, NOT `len`):
                //   if (raw >= len) start_tmp = len;
                //   else if (raw <= -len) start_tmp = 0;
                //   else { let t = raw | 0; start_tmp = (t < 0) ? (len + t) : t; }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Gte),
                    pc_site: None,
                });
                let jf_lt_len = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::IfFalse(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(start_tmp)),
                    pc_site: None,
                });
                let jmp_start_done_1 = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Goto(0)),
                    pc_site: None,
                });

                let check_neg_clamp = rep.len();
                rep[jf_lt_len].op = IrOp::Bytecode(Instruction::IfFalse(check_neg_clamp as u32));
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Neg),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Lte),
                    pc_site: None,
                });
                let jf_in_range = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::IfFalse(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(start_tmp)),
                    pc_site: None,
                });
                let jmp_start_done_2 = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Goto(0)),
                    pc_site: None,
                });

                // `-len < raw < len` (or `NaN`): `t = raw | 0` truncates toward zero (`NaN | 0 === 0`).
                let in_range_branch = rep.len();
                rep[jf_in_range].op = IrOp::Bytecode(Instruction::IfFalse(in_range_branch as u32));
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::BitOr),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(start_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(start_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Lt),
                    pc_site: None,
                });
                let jf_trunc_nonneg = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::IfFalse(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(start_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Add),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(start_tmp)),
                    pc_site: None,
                });

                let start_done = rep.len();
                rep[jmp_start_done_1].op = IrOp::Bytecode(Instruction::Goto(start_done as u32));
                rep[jmp_start_done_2].op = IrOp::Bytecode(Instruction::Goto(start_done as u32));
                rep[jf_trunc_nonneg].op = IrOp::Bytecode(Instruction::IfFalse(start_done as u32));

                // `max_del_tmp = len_tmp - start_tmp`
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(len_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(start_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Sub),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(max_del_tmp)),
                    pc_site: None,
                });

                // Compute `del_tmp = actualDeleteCount` in `0..=max_del_tmp`:
                if arg_tmps.len() == 1 {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(max_del_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(del_tmp)),
                        pc_site: None,
                    });
                } else {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(del_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[1])),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(max_del_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Gte),
                        pc_site: None,
                    });
                    let jf_del_lt_max = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::IfFalse(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(max_del_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(del_tmp)),
                        pc_site: None,
                    });
                    let jmp_del_done = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Goto(0)),
                        pc_site: None,
                    });

                    let del_lt_max = rep.len();
                    rep[jf_del_lt_max].op = IrOp::Bytecode(Instruction::IfFalse(del_lt_max as u32));
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[1])),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Gt),
                        pc_site: None,
                    });
                    let jf_del_nonpos = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::IfFalse(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[1])),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::BitOr),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(del_tmp)),
                        pc_site: None,
                    });

                    let del_done = rep.len();
                    rep[jmp_del_done].op = IrOp::Bytecode(Instruction::Goto(del_done as u32));
                    rep[jf_del_nonpos].op = IrOp::Bytecode(Instruction::IfFalse(del_done as u32));
                }

                // Loop `cnt = 0 .. del_tmp`: optionally record `removed[cnt] = arr[start_tmp]`, then `removeAt(start_tmp)`.
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(cnt_tmp)),
                    pc_site: None,
                });
                let loop_top = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(cnt_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(del_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Lt),
                    pc_site: None,
                });
                let jf_pos = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::IfFalse(0)),
                    pc_site: None,
                });
                if let Some(rt) = removed_tmp {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(rt)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(cnt_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArg(0)),
                        pc_site: None,
                    });
                    for &kc in prefix_keys {
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetField(kc)),
                            pc_site: None,
                        });
                    }
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(start_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArrayEl),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutArrayEl),
                        pc_site: None,
                    });
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(rem_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(start_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(2)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(cnt_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(1)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Add),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(cnt_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Goto(loop_top as u32)),
                    pc_site: None,
                });
                let loop_end = rep.len();
                rep[jf_pos].op = IrOp::Bytecode(Instruction::IfFalse(loop_end as u32));

                if arg_tmps.len() > 2 {
                    let (ins_name, ins_loc) = cache.ensure_nested_array_op(
                        slice_ty,
                        prefix_names,
                        "insert",
                        mod_id,
                        span,
                    )?;
                    let ins_cv = bind_bundle_local_in_module_fn(
                        prog,
                        extra_closures,
                        mod_id,
                        fn_id,
                        ins_loc,
                        &ins_name,
                    )?;
                    for (k, &item_tmp) in arg_tmps[2..].iter().enumerate() {
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetVarRef(ins_cv)),
                            pc_site: None,
                        });
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetArg(0)),
                            pc_site: None,
                        });
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetLocal(start_tmp)),
                            pc_site: None,
                        });
                        if k > 0 {
                            rep.push(SpannedIrOp {
                                op: IrOp::Bytecode(Instruction::PushI32(k as i32)),
                                pc_site: None,
                            });
                            rep.push(SpannedIrOp {
                                op: IrOp::Bytecode(Instruction::Add),
                                pc_site: None,
                            });
                        }
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetLocal(item_tmp)),
                            pc_site: None,
                        });
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Call(3)),
                            pc_site: None,
                        });
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::PutArg(0)),
                            pc_site: None,
                        });
                    }
                }
                shapes_emitted.push(format!("array-splice:{rem_name}"));
            }
        }
        _ => return Ok(None),
    }

    // In-place replacement ops (`set`, `splice` with inserted items) dirty both `ArrayStructure`
    // and `ArrayElements`. Pure append/insert (`push`/`unshift`/`insert`) and pure removal
    // (`pop`/`shift`/`clear`/`truncate`/`removeAt`/`removeWhere`/`splice` without inserts) only
    // dirty `ArrayStructure` so pure appends/removals skip patching untouched surviving `<For>` rows,
    // while setting bit 1 (add) / bit 0 (remove) in `__pui_arr_sf` so same-frame key reuse
    // (`__pui_arr_sf === 3`) forces surviving-row patching.
    let spath = ModelPath::ArrayStructure(prefix_names.to_vec());
    let epath = ModelPath::ArrayElements(prefix_names.to_vec());
    let replaces_elements = method_name == "set" || (method_name == "splice" && arg_tmps.len() > 2);
    let mask = dirty
        .domains
        .get(dom_id)
        .map(|d| {
            if replaces_elements {
                d.write_mask_for([&spath, &epath])
            } else {
                d.write_mask_for([&spath])
            }
        })
        .unwrap_or_default();
    append_dirty_mask_or_ir(
        prog,
        extra_closures,
        dirty_slots,
        mod_id,
        fn_id,
        dom_id,
        &mask,
        &mut rep,
    )?;
    let struct_flag_bit: i32 = match method_name {
        "pop" | "shift" | "clear" | "truncate" | "removeAt" | "removeWhere" => 1,
        "splice" if arg_tmps.len() <= 2 => 1,
        "push" | "unshift" | "insert" => 2,
        _ => 0,
    };
    if struct_flag_bit != 0 {
        let sf_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            dirty_slots.array_struct_flags_local,
            "__pui_arr_sf",
        )?;
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(sf_cv)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PushI32(struct_flag_bit)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::BitOr),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutVarRef(sf_cv)),
            pc_site: None,
        });
    }

    if !is_dropped {
        if let Some(rt) = ret_tmp {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(rt)),
                pc_site: None,
            });
        } else {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Undefined),
                pc_site: None,
            });
        }
    }

    Ok(Some((stmt_end, rep)))
}

fn inline_remove_where_predicate_ops(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    fn_id: FunctionId,
    pred_fid: FunctionId,
    prefix_keys: &[u32],
    outer_idx_and_inner_keys: Option<(u16, &[u32])>,
    i_tmp: u16,
    pred_res_tmp: u16,
    rep: &mut Vec<SpannedIrOp>,
) -> Result<(), String> {
    let (p0_local, p1_local, p_end, pred_ops, pred_closures, pred_local_cnt) = {
        let tree = &prog.modules[mod_id].tree;
        let pfunc = &tree.functions[pred_fid];
        let param_local = |pidx: usize| -> Option<u16> {
            let pname = pfunc
                .parameters
                .get(pidx)
                .and_then(|n| *n)
                .map(|nid| tree.names.name(nid))?;
            pfunc.bindings.iter().find_map(|b| match b.storage {
                BindingStorage::Local(l) if tree.names.name(b.name) == pname => Some(l),
                _ => None,
            })
        };
        let pe = pfunc
            .ops
            .iter()
            .position(|s| matches!(s.op, IrOp::ParameterInitializationEnd))
            .map_or(0, |p| p + 1);
        let cloned_ops: Vec<SpannedIrOp> = pfunc.ops.iter().map(clone_spanned_ir_op).collect();
        (
            param_local(0),
            param_local(1),
            pe,
            cloned_ops,
            pfunc.closure_variables.clone(),
            pfunc.locals.len(),
        )
    };

    // Map `pred_fid` locals (other than `p0_local` / `p1_local`) to fresh temp locals in `fn_id`
    let mut local_map = vec![0u16; pred_local_cnt];
    for (idx, dst) in local_map.iter_mut().enumerate() {
        let lu = idx as u16;
        if Some(lu) != p0_local && Some(lu) != p1_local {
            *dst = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
        }
    }

    // Copy `pred_fid` constants into `fn_id` on demand
    let mut const_map: BTreeMap<u32, u32> = BTreeMap::new();
    let mut map_const = |old_c: u32, prog_mut: &mut LinkedProgram| -> Result<u32, String> {
        if let Some(&nc) = const_map.get(&old_c) {
            return Ok(nc);
        }
        let cloned_c = match prog_mut.modules[mod_id].tree.functions[pred_fid]
            .constants
            .get(old_c as usize)
            .ok_or_else(|| "missing constant in removeWhere predicate".to_owned())?
        {
            IrConstant::Primitive(crate::engine::value::PrimitiveValue::String(s))
            | IrConstant::AtomString(s) => {
                let s_cloned = s.clone();
                let nc = ensure_ir_string_const(
                    &mut prog_mut.modules[mod_id].tree.functions[fn_id],
                    s_cloned,
                )
                .map_err(|e| e.to_string())?;
                const_map.insert(old_c, nc);
                return Ok(nc);
            }
            IrConstant::Primitive(v) => IrConstant::Primitive(v.clone()),
            IrConstant::RegExp { pattern, program } => IrConstant::RegExp {
                pattern: pattern.clone(),
                program: Rc::clone(program),
            },
            IrConstant::Child(cfid) => IrConstant::Child(*cfid),
            IrConstant::TemplateObject(_) => {
                return Err(
                    "unsupported template object constant in removeWhere predicate".to_owned(),
                );
            }
        };
        let func = &mut prog_mut.modules[mod_id].tree.functions[fn_id];
        let nc = u32::try_from(func.constants.len())
            .map_err(|_| "constant pool overflow in removeWhere inline".to_owned())?;
        func.constants.push(cloned_c);
        const_map.insert(old_c, nc);
        Ok(nc)
    };

    let emit_elem_read = |dst: &mut Vec<SpannedIrOp>| {
        dst.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArg(0)),
            pc_site: None,
        });
        for &kc in prefix_keys {
            dst.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(kc)),
                pc_site: None,
            });
        }
        if let Some((outer_idx_tmp, inner_keys)) = outer_idx_and_inner_keys {
            dst.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
                pc_site: None,
            });
            dst.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            for &ik in inner_keys {
                dst.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(ik)),
                    pc_site: None,
                });
            }
        }
        dst.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
            pc_site: None,
        });
        dst.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArrayEl),
            pc_site: None,
        });
    };

    let mut old_to_rep: BTreeMap<usize, usize> = BTreeMap::new();
    let mut pending_jumps: Vec<(usize, usize)> = Vec::new();
    let mut return_gotos: Vec<usize> = Vec::new();

    let pred_total_len = pred_ops.len();
    for (src_idx, sop) in pred_ops.into_iter().enumerate().skip(p_end) {
        old_to_rep.insert(src_idx, rep.len());
        match sop.op {
            IrOp::UiMark(_)
            | IrOp::EnterScope(_)
            | IrOp::LeaveScope(_)
            | IrOp::ParameterInitializationEnd => {}
            IrOp::PushConstant(c) => {
                let nc = map_const(c, prog)?;
                rep.push(SpannedIrOp {
                    op: IrOp::PushConstant(nc),
                    pc_site: None,
                });
            }
            IrOp::MakeClosure(c) => {
                let nc = map_const(c, prog)?;
                rep.push(SpannedIrOp {
                    op: IrOp::MakeClosure(nc),
                    pc_site: None,
                });
            }
            IrOp::Bytecode(insn) => match insn {
                Instruction::GetArg(0) => emit_elem_read(rep),
                Instruction::GetArg(1) => rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                    pc_site: None,
                }),
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if Some(l) == p0_local => {
                    emit_elem_read(rep);
                }
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if Some(l) == p1_local => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                        pc_site: None,
                    });
                }
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(local_map[usize::from(l)])),
                        pc_site: None,
                    });
                }
                Instruction::PutLocal(l)
                | Instruction::PutLocalCheck(l)
                | Instruction::InitializeLocal(l) => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(local_map[usize::from(l)])),
                        pc_site: None,
                    });
                }
                Instruction::SetLocal(l) | Instruction::SetLocalCheck(l) => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::SetLocal(local_map[usize::from(l)])),
                        pc_site: None,
                    });
                }
                Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_) => {}
                Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv) => {
                    let cv_entry = pred_closures
                        .get(usize::from(cv))
                        .ok_or_else(|| "invalid closure var in removeWhere predicate".to_owned())?;
                    let mapped_insn = match cv_entry.source {
                        ClosureSource::ParentLocal(pl) => Instruction::GetLocal(pl),
                        ClosureSource::ParentArgument(pa) => Instruction::GetArg(pa),
                        ClosureSource::ParentClosure(pcv) => Instruction::GetVarRef(pcv),
                        _ => {
                            return Err(
                                "unsupported closure source in removeWhere predicate".to_owned()
                            );
                        }
                    };
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(mapped_insn),
                        pc_site: None,
                    });
                }
                Instruction::GetField(c) => {
                    let nc = map_const(c, prog)?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(nc)),
                        pc_site: None,
                    });
                }
                Instruction::GetField2(c) => {
                    let nc = map_const(c, prog)?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField2(nc)),
                        pc_site: None,
                    });
                }
                Instruction::PutField(c) => {
                    let nc = map_const(c, prog)?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutField(nc)),
                        pc_site: None,
                    });
                }
                Instruction::DefineField(c) => {
                    let nc = map_const(c, prog)?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::DefineField(nc)),
                        pc_site: None,
                    });
                }
                Instruction::PushConst(c) => {
                    let nc = map_const(c, prog)?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushConst(nc)),
                        pc_site: None,
                    });
                }
                Instruction::SetName(c) => {
                    let nc = map_const(c, prog)?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::SetName(nc)),
                        pc_site: None,
                    });
                }
                Instruction::IfFalse(t) => {
                    let pos = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::IfFalse(0)),
                        pc_site: None,
                    });
                    pending_jumps.push((pos, t as usize));
                }
                Instruction::IfTrue(t) => {
                    let pos = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::IfTrue(0)),
                        pc_site: None,
                    });
                    pending_jumps.push((pos, t as usize));
                }
                Instruction::Goto(t) => {
                    let pos = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Goto(0)),
                        pc_site: None,
                    });
                    pending_jumps.push((pos, t as usize));
                }
                Instruction::Return => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(pred_res_tmp)),
                        pc_site: None,
                    });
                    let gpos = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Goto(0)),
                        pc_site: None,
                    });
                    return_gotos.push(gpos);
                }
                other => {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(other),
                        pc_site: None,
                    });
                }
            },
            _ => {
                return Err("unsupported IR op inside removeWhere predicate".to_owned());
            }
        }
    }

    let after_pred_pos = rep.len();
    old_to_rep.insert(pred_total_len, after_pred_pos);

    for (pos, old_t) in pending_jumps {
        let new_t = *old_to_rep
            .get(&old_t)
            .ok_or_else(|| format!("unmapped jump target {old_t} in removeWhere predicate"))?;
        if let IrOp::Bytecode(ref mut insn) = rep[pos].op
            && let Some(target_mut) = instruction_jump_target_mut(insn)
        {
            *target_mut = new_t as u32;
        }
    }
    for gpos in return_gotos {
        rep[gpos].op = IrOp::Bytecode(Instruction::Goto(after_pred_pos as u32));
    }
    Ok(())
}

fn try_rewrite_array_index_mutation(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    codecs: &SynthesizedCodecs,
    dirty_slots: &mut DirtyRuntimeSlots,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    slice_ty: &ModelType,
    _cursor: usize,
    after_prefix: usize,
    prefix_keys: &[u32],
    prefix_names: &[String],
    shapes_emitted: &mut Vec<String>,
) -> Result<Option<(usize, Vec<SpannedIrOp>)>, String> {
    let span = prog.modules[mod_id].tree.functions[fn_id].source.span;

    // 0. Check for 2D nested linear array method or 2D nested array element write:
    //    `d.f0...a[idx].g0...b.<method>(...args)` or `d.f0...a[idx].g0...b[idx2](.h0...hk)? = val`!
    if let Some(res_2d) = try_rewrite_nested_2d_array_mutation(
        prog,
        layout,
        dirty,
        codecs,
        dirty_slots,
        cache,
        extra_closures,
        mod_id,
        fn_id,
        dom_id,
        slice_ty,
        after_prefix,
        prefix_keys,
        prefix_names,
        shapes_emitted,
    )? {
        return Ok(Some(res_2d));
    }

    // 1. Direct element write `d.a[idx] = val;` (`<idx>; <val>; Insert3; PutArrayEl; [Drop]`)
    //    or compound `d.a[idx] += val;` (`<idx>; GetArrayEl3; <modify>; Insert3; PutArrayEl; [Drop]`)
    //    or postfix `d.a[idx]++;` (`<idx>; GetArrayEl3; PostInc|PostDec; Perm4; PutArrayEl; [Drop]`)
    enum ElemWriteMode {
        Direct {
            val_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        Compound {
            mod_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        Postfix {
            inc_op: Instruction,
            stmt_end: usize,
            has_drop: bool,
        },
        FieldDirect {
            elem_keys: Vec<u32>,
            elem_names: Vec<String>,
            val_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        FieldCompound {
            elem_keys: Vec<u32>,
            elem_names: Vec<String>,
            last_kc: u32,
            mod_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        FieldPostfix {
            elem_keys: Vec<u32>,
            elem_names: Vec<String>,
            last_kc: u32,
            inc_op: Instruction,
            stmt_end: usize,
            has_drop: bool,
        },
    }

    let parsed_opt: Option<(Range<usize>, ElemWriteMode)> = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;

        if let Some(idx_end) = find_n_values_end_until(ops, after_prefix, ops.len(), 1, |ie| {
            ie < ops.len()
                && matches!(
                    ops[ie].op,
                    IrOp::Bytecode(Instruction::GetArrayEl3 | Instruction::GetArrayEl)
                )
        }) {
            let idx_range = after_prefix..idx_end;
            if matches!(ops[idx_end].op, IrOp::Bytecode(Instruction::GetArrayEl3)) {
                if idx_end + 3 < ops.len()
                    && matches!(ops[idx_end + 2].op, IrOp::Bytecode(Instruction::Perm4))
                    && matches!(ops[idx_end + 3].op, IrOp::Bytecode(Instruction::PutArrayEl))
                    && let IrOp::Bytecode(
                        ref post_i @ (Instruction::PostInc | Instruction::PostDec),
                    ) = ops[idx_end + 1].op
                {
                    let inc_op = if matches!(post_i, Instruction::PostInc) {
                        Instruction::Inc
                    } else {
                        Instruction::Dec
                    };
                    let hd = idx_end + 4 < ops.len()
                        && matches!(ops[idx_end + 4].op, IrOp::Bytecode(Instruction::Drop));
                    Some((
                        idx_range,
                        ElemWriteMode::Postfix {
                            inc_op,
                            stmt_end: idx_end + 4 + usize::from(hd),
                            has_drop: hd,
                        },
                    ))
                } else if let Some(mend) = find_compound_modify_end(ops, idx_end + 1, true) {
                    let hd = mend + 2 < ops.len()
                        && matches!(ops[mend + 2].op, IrOp::Bytecode(Instruction::Drop));
                    Some((
                        idx_range,
                        ElemWriteMode::Compound {
                            mod_range: (idx_end + 1)..mend,
                            stmt_end: mend + 2 + usize::from(hd),
                            has_drop: hd,
                        },
                    ))
                } else {
                    None
                }
            } else {
                // Element sub-field write: `GetArrayEl; [GetField(g0)...]; ...; PutField(gk)`
                let mut p = idx_end + 1;
                let mut e_keys = Vec::new();
                let mut e_names = Vec::new();
                while p < ops.len() {
                    if let IrOp::Bytecode(Instruction::GetField(kc)) = ops[p].op
                        && let Some(gn) = ir_const_string(func, kc)
                    {
                        e_keys.push(kc);
                        e_names.push(gn);
                        p += 1;
                    } else {
                        break;
                    }
                }
                if p < ops.len()
                    && let IrOp::Bytecode(Instruction::GetField2(last_kc)) = ops[p].op
                    && let Some(last_gn) = ir_const_string(func, last_kc)
                {
                    let mut full_enames = e_names.clone();
                    full_enames.push(last_gn);
                    if p + 3 < ops.len()
                        && matches!(ops[p + 2].op, IrOp::Bytecode(Instruction::Perm3))
                        && matches!(ops[p + 3].op, IrOp::Bytecode(Instruction::PutField(k)) if k == last_kc)
                        && let IrOp::Bytecode(
                            ref post_i @ (Instruction::PostInc | Instruction::PostDec),
                        ) = ops[p + 1].op
                    {
                        let inc_op = if matches!(post_i, Instruction::PostInc) {
                            Instruction::Inc
                        } else {
                            Instruction::Dec
                        };
                        let hd = p + 4 < ops.len()
                            && matches!(ops[p + 4].op, IrOp::Bytecode(Instruction::Drop));
                        Some((
                            idx_range,
                            ElemWriteMode::FieldPostfix {
                                elem_keys: e_keys,
                                elem_names: full_enames,
                                last_kc,
                                inc_op,
                                stmt_end: p + 4 + usize::from(hd),
                                has_drop: hd,
                            },
                        ))
                    } else if let Some(mend) = find_compound_modify_end(ops, p + 1, false)
                        && matches!(ops[mend + 1].op, IrOp::Bytecode(Instruction::PutField(k)) if k == last_kc)
                    {
                        let hd = mend + 2 < ops.len()
                            && matches!(ops[mend + 2].op, IrOp::Bytecode(Instruction::Drop));
                        Some((
                            idx_range,
                            ElemWriteMode::FieldCompound {
                                elem_keys: e_keys,
                                elem_names: full_enames,
                                last_kc,
                                mod_range: (p + 1)..mend,
                                stmt_end: mend + 2 + usize::from(hd),
                                has_drop: hd,
                            },
                        ))
                    } else {
                        None
                    }
                } else if let Some(vend) = find_n_values_end_until(ops, p, ops.len(), 1, |ve| {
                    ve + 1 < ops.len()
                        && matches!(ops[ve].op, IrOp::Bytecode(Instruction::Insert2))
                        && matches!(ops[ve + 1].op, IrOp::Bytecode(Instruction::PutField(_)))
                }) && let IrOp::Bytecode(Instruction::PutField(last_kc)) =
                    ops[vend + 1].op
                    && let Some(last_gn) = ir_const_string(func, last_kc)
                {
                    let mut full_enames = e_names.clone();
                    full_enames.push(last_gn);
                    let hd = vend + 2 < ops.len()
                        && matches!(ops[vend + 2].op, IrOp::Bytecode(Instruction::Drop));
                    Some((
                        idx_range,
                        ElemWriteMode::FieldDirect {
                            elem_keys: e_keys,
                            elem_names: full_enames,
                            val_range: p..vend,
                            stmt_end: vend + 2 + usize::from(hd),
                            has_drop: hd,
                        },
                    ))
                } else {
                    None
                }
            }
        } else if let Some(vend) = find_n_values_end_until(ops, after_prefix, ops.len(), 2, |ve| {
            ve + 1 < ops.len()
                && matches!(ops[ve].op, IrOp::Bytecode(Instruction::Insert3))
                && matches!(ops[ve + 1].op, IrOp::Bytecode(Instruction::PutArrayEl))
        }) && let Some(parts) = split_balanced_arg_slices(ops, after_prefix..vend, 2)
        {
            let hd = vend + 2 < ops.len()
                && matches!(ops[vend + 2].op, IrOp::Bytecode(Instruction::Drop));
            Some((
                parts[0].clone(),
                ElemWriteMode::Direct {
                    val_range: parts[1].clone(),
                    stmt_end: vend + 2 + usize::from(hd),
                    has_drop: hd,
                },
            ))
        } else {
            None
        }
    };

    let Some((idx_range, mode)) = parsed_opt else {
        return Ok(None);
    };

    let tmp_idx = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
    let tmp_val = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
    let mut rep = Vec::new();
    push_relocated_slice(
        &mut rep,
        &prog.modules[mod_id].tree.functions[fn_id].ops,
        idx_range,
    );
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::PutLocal(tmp_idx)),
        pc_site: None,
    });

    let (stmt_end, has_drop, elem_field_chain) = match mode {
        ElemWriteMode::Direct {
            val_range,
            stmt_end,
            has_drop,
        } => {
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                val_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, Vec::new())
        }
        ElemWriteMode::Compound {
            mod_range,
            stmt_end,
            has_drop,
        } => {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                mod_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, Vec::new())
        }
        ElemWriteMode::Postfix {
            inc_op,
            stmt_end,
            has_drop,
        } => {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(inc_op),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, Vec::new())
        }
        ElemWriteMode::FieldDirect {
            elem_names,
            val_range,
            stmt_end,
            has_drop,
            ..
        } => {
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                val_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, elem_names)
        }
        ElemWriteMode::FieldCompound {
            elem_keys,
            elem_names,
            last_kc,
            mod_range,
            stmt_end,
            has_drop,
        } => {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            for &ek in &elem_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(ek)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(last_kc)),
                pc_site: None,
            });
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                mod_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, elem_names)
        }
        ElemWriteMode::FieldPostfix {
            elem_keys,
            elem_names,
            last_kc,
            inc_op,
            stmt_end,
            has_drop,
        } => {
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(0)),
                pc_site: None,
            });
            for &kc in prefix_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(kc)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            for &ek in &elem_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(ek)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(last_kc)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(inc_op),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, elem_names)
        }
    };

    let (upd_name, upd_loc) = cache.ensure_array_elem_field_setter(
        slice_ty,
        prefix_names,
        &elem_field_chain,
        mod_id,
        span,
    )?;
    let upd_cv =
        bind_bundle_local_in_module_fn(prog, extra_closures, mod_id, fn_id, upd_loc, &upd_name)?;

    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetArg(0)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetLocal(tmp_val)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::Call(3)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::PutArg(0)),
        pc_site: None,
    });

    // Dirty mask in `dom_id`: `Shared<T>` islands dirty `Field(prefix_names)` as one unit;
    // linear arrays dirty `ArrayElements(prefix_names)` plus element-domain write mask & dirty-row notify!
    let resolved_arr_ty = layout.resolve_field_chain(slice_ty, prefix_names);
    let wpath = if matches!(resolved_arr_ty, Some(ModelType::Shared)) {
        ModelPath::Field(prefix_names.to_vec())
    } else {
        ModelPath::ArrayElements(prefix_names.to_vec())
    };
    let mask = dirty
        .domains
        .get(dom_id)
        .map(|d| d.write_mask_for([&wpath]))
        .unwrap_or_default();
    append_dirty_mask_or_ir(
        prog,
        extra_closures,
        dirty_slots,
        mod_id,
        fn_id,
        dom_id,
        &mask,
        &mut rep,
    )?;

    if let Some(ModelType::Array(elem_ty)) = &resolved_arr_ty
        && let Some(&elem_dom_id) = layout.elem_type_to_domain.get(elem_ty.as_ref())
    {
        let fpath = ModelPath::Field(elem_field_chain);
        let emask = dirty
            .domains
            .get(elem_dom_id)
            .map(|d| d.write_mask_for([&fpath]))
            .unwrap_or_default();
        append_dirty_mask_or_ir(
            prog,
            extra_closures,
            dirty_slots,
            mod_id,
            fn_id,
            elem_dom_id,
            &emask,
            &mut rep,
        )?;
    }

    if dom_id == 0 && matches!(resolved_arr_ty, Some(ModelType::Array(_))) {
        let (_, regs_loc) = dirty_slots.ensure_array_path_regions(prefix_names, cache.linker)?;
        let notify_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            dirty_slots.notify_dirty_row_local,
            "__pui_notify_dirty_row",
        )?;
        let regs_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            regs_loc,
            "__pui_arr_regs",
        )?;
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(notify_cv)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(regs_cv)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(tmp_idx)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(2)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Drop),
            pc_site: None,
        });
    }

    if !has_drop {
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(tmp_val)),
            pc_site: None,
        });
    }

    shapes_emitted.push(format!("array-with:{upd_name}"));
    Ok(Some((stmt_end, rep)))
}

#[allow(clippy::too_many_lines)]
fn try_rewrite_nested_2d_array_mutation(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    codecs: &SynthesizedCodecs,
    dirty_slots: &mut DirtyRuntimeSlots,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    dom_id: DomainId,
    slice_ty: &ModelType,
    after_prefix: usize,
    prefix_keys: &[u32],
    prefix_names: &[String],
    shapes_emitted: &mut Vec<String>,
) -> Result<Option<(usize, Vec<SpannedIrOp>)>, String> {
    let Some(ModelType::Array(outer_elem_box)) = layout.resolve_field_chain(slice_ty, prefix_names)
    else {
        return Ok(None);
    };
    let outer_elem_ty = (*outer_elem_box).clone();
    let span = prog.modules[mod_id].tree.functions[fn_id].source.span;

    // Parse `<outer_idx>; GetArrayEl; GetField(g0)...` where `g0...` resolves to `ModelType::Array(inner_elem)`
    let header_opt = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        let Some(outer_ie) = find_n_values_end_until(ops, after_prefix, ops.len(), 1, |ie| {
            ie < ops.len() && matches!(ops[ie].op, IrOp::Bytecode(Instruction::GetArrayEl))
        }) else {
            return Ok(None);
        };
        let outer_idx_range = after_prefix..outer_ie;
        let mut p = outer_ie + 1;
        let mut inner_keys = Vec::new();
        let mut inner_names = Vec::new();
        while p < ops.len() {
            if let IrOp::Bytecode(Instruction::GetField(kc)) = ops[p].op
                && let Some(gn) = ir_const_string(func, kc)
            {
                inner_keys.push(kc);
                inner_names.push(gn);
                p += 1;
                if matches!(
                    layout.resolve_field_chain(&outer_elem_ty, &inner_names),
                    Some(ModelType::Array(_))
                ) {
                    // Keep consuming only if the array isn't immediately indexed/method-called here
                    break;
                }
            } else {
                break;
            }
        }
        if inner_names.is_empty() {
            None
        } else if let Some(ModelType::Array(inner_elem_box)) =
            layout.resolve_field_chain(&outer_elem_ty, &inner_names)
        {
            Some((
                outer_idx_range,
                inner_keys,
                inner_names,
                (*inner_elem_box).clone(),
                p,
            ))
        } else {
            None
        }
    };
    let Some((outer_idx_range, inner_keys, inner_names, inner_elem_ty, after_inner_arr)) =
        header_opt
    else {
        return Ok(None);
    };

    let emit_2d_arr_get = |dst: &mut Vec<SpannedIrOp>, outer_idx_loc: u16| {
        dst.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArg(0)),
            pc_site: None,
        });
        for &kc in prefix_keys {
            dst.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(kc)),
                pc_site: None,
            });
        }
        dst.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_loc)),
            pc_site: None,
        });
        dst.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArrayEl),
            pc_site: None,
        });
        for &ik in &inner_keys {
            dst.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(ik)),
                pc_site: None,
            });
        }
    };

    // ---- Case 2D-A: Nested array method `d.f0...a[outer_idx].g0...b.<method>(...args)` ----
    let method_opt = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        if after_inner_arr < ops.len()
            && let IrOp::Bytecode(Instruction::GetField2(mkc)) = ops[after_inner_arr].op
            && let Some(mname) = ir_const_string(func, mkc)
            && matches!(
                mname.as_str(),
                "push"
                    | "unshift"
                    | "pop"
                    | "shift"
                    | "clear"
                    | "reverse"
                    | "truncate"
                    | "removeAt"
                    | "insert"
                    | "swap"
                    | "move"
                    | "set"
                    | "removeWhere"
            )
        {
            let mut found = None;
            for cand in (after_inner_arr + 1)..ops.len() {
                if let IrOp::Bytecode(Instruction::CallMethod(argc_u16)) = ops[cand].op {
                    let ac = usize::from(argc_u16);
                    if let Some(ranges) =
                        split_balanced_arg_slices(ops, (after_inner_arr + 1)..cand, ac)
                    {
                        let dropped = cand + 1 < ops.len()
                            && matches!(ops[cand + 1].op, IrOp::Bytecode(Instruction::Drop));
                        found = Some((mname, cand, ac, ranges, dropped));
                        break;
                    }
                }
            }
            found
        } else {
            None
        }
    };

    if let Some((method_name, call_pc, argc, arg_ranges, is_dropped)) = method_opt {
        let stmt_end = call_pc + 1 + usize::from(is_dropped);
        let inline_callback_fid = if method_name == "removeWhere" && argc == 1 {
            let func = &prog.modules[mod_id].tree.functions[fn_id];
            let ar = &arg_ranges[0];
            let non_noop: Vec<&IrOp> = func.ops[ar.clone()]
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
            if non_noop.len() == 1
                && let IrOp::MakeClosure(mc) = *non_noop[0]
                && let Some(IrConstant::Child(pfid)) = func.constants.get(mc as usize)
            {
                Some(*pfid)
            } else {
                None
            }
        } else {
            None
        };

        let outer_idx_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
        let mut rep = Vec::new();
        push_relocated_slice(
            &mut rep,
            &prog.modules[mod_id].tree.functions[fn_id].ops,
            outer_idx_range,
        );
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutLocal(outer_idx_tmp)),
            pc_site: None,
        });

        let mut arg_tmps = Vec::with_capacity(argc);
        if inline_callback_fid.is_none() {
            for ar in &arg_ranges {
                let t = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                push_relocated_slice(
                    &mut rep,
                    &prog.modules[mod_id].tree.functions[fn_id].ops,
                    ar.clone(),
                );
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(t)),
                    pc_site: None,
                });
                arg_tmps.push(t);
            }
        }

        let len_c = ensure_ir_string_const(
            &mut prog.modules[mod_id].tree.functions[fn_id],
            JsString::from_static("length"),
        )
        .map_err(|e| e.to_string())?;

        let mut ret_tmp =
            if !is_dropped && matches!(method_name.as_str(), "pop" | "shift" | "removeAt") {
                let rt = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let idx_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                match method_name.as_str() {
                    "pop" => {
                        emit_2d_arr_get(&mut rep, outer_idx_tmp);
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetField(len_c)),
                            pc_site: None,
                        });
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::PushI32(1)),
                            pc_site: None,
                        });
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Sub),
                            pc_site: None,
                        });
                    }
                    "shift" => {
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::PushI32(0)),
                            pc_site: None,
                        });
                    }
                    "removeAt" => {
                        if arg_tmps.is_empty() {
                            return Ok(None);
                        }
                        rep.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                            pc_site: None,
                        });
                    }
                    _ => unreachable!(),
                }
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(idx_tmp)),
                    pc_site: None,
                });
                if inner_elem_ty.is_linear_heap()
                    && let Some((clone_name, clone_loc)) =
                        codecs.clone_locals.get(&inner_elem_ty).cloned()
                {
                    let clone_cv = bind_bundle_local_in_module_fn(
                        prog,
                        extra_closures,
                        mod_id,
                        fn_id,
                        clone_loc,
                        &clone_name,
                    )?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Undefined),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(idx_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Gte),
                        pc_site: None,
                    });
                    let jf1 = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::IfFalse(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(idx_tmp)),
                        pc_site: None,
                    });
                    emit_2d_arr_get(&mut rep, outer_idx_tmp);
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(len_c)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Lt),
                        pc_site: None,
                    });
                    let jf2 = rep.len();
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::IfFalse(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetVarRef(clone_cv)),
                        pc_site: None,
                    });
                    emit_2d_arr_get(&mut rep, outer_idx_tmp);
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(idx_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArrayEl),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Call(1)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                        pc_site: None,
                    });
                    let end_clone = rep.len() as u32;
                    rep[jf1].op = IrOp::Bytecode(Instruction::IfFalse(end_clone));
                    rep[jf2].op = IrOp::Bytecode(Instruction::IfFalse(end_clone));
                } else {
                    emit_2d_arr_get(&mut rep, outer_idx_tmp);
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(idx_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArrayEl),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                        pc_site: None,
                    });
                }
                Some(rt)
            } else {
                None
            };

        let lift_inner_op = |cache_mut: &mut UpdaterCache<'_>,
                             op_tag: &str,
                             hints: &[TsTypeHint]|
         -> Result<(String, u16), String> {
            let (elem_upd_name, elem_upd_loc) = cache_mut.ensure_nested_array_op(
                &outer_elem_ty,
                &inner_names,
                op_tag,
                mod_id,
                span,
            )?;
            cache_mut.wrap_updater_at_array_elem(
                slice_ty,
                prefix_names,
                &elem_upd_name,
                elem_upd_loc,
                hints,
                mod_id,
                span,
            )
        };

        match method_name.as_str() {
            "push" | "unshift" => {
                let (upd_name, upd_loc) =
                    lift_inner_op(cache, &method_name, &[TsTypeHint::Unknown])?;
                let upd_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    upd_loc,
                    &upd_name,
                )?;
                let ordered: Vec<u16> = if method_name == "unshift" {
                    arg_tmps.iter().copied().rev().collect()
                } else {
                    arg_tmps.clone()
                };
                for at in ordered {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetArg(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(at)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Call(3)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutArg(0)),
                        pc_site: None,
                    });
                }
                if !is_dropped {
                    let rt = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                    emit_2d_arr_get(&mut rep, outer_idx_tmp);
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetField(len_c)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(rt)),
                        pc_site: None,
                    });
                    ret_tmp = Some(rt);
                }
                shapes_emitted.push(format!("array2d-{method_name}:{upd_name}"));
            }
            "pop" | "shift" | "clear" | "reverse" => {
                let (upd_name, upd_loc) = lift_inner_op(cache, &method_name, &[])?;
                let upd_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    upd_loc,
                    &upd_name,
                )?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(2)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
                shapes_emitted.push(format!("array2d-{method_name}:{upd_name}"));
            }
            "removeWhere" if inline_callback_fid.is_some() => {
                let pred_fid = inline_callback_fid.expect("checked Some");
                let (rem_name, rem_loc) = lift_inner_op(cache, "removeAt", &[TsTypeHint::Number])?;
                let rem_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    rem_loc,
                    &rem_name,
                )?;
                let i_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let pred_res_tmp =
                    alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                let removed_cnt_tmp = if !is_dropped {
                    let c = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(0)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(c)),
                        pc_site: None,
                    });
                    ret_tmp = Some(c);
                    Some(c)
                } else {
                    None
                };
                emit_2d_arr_get(&mut rep, outer_idx_tmp);
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(len_c)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(1)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Sub),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                    pc_site: None,
                });
                let loop_top = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Gte),
                    pc_site: None,
                });
                let exit_jf = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::IfFalse(0)),
                    pc_site: None,
                });
                inline_remove_where_predicate_ops(
                    prog,
                    mod_id,
                    fn_id,
                    pred_fid,
                    prefix_keys,
                    Some((outer_idx_tmp, &inner_keys)),
                    i_tmp,
                    pred_res_tmp,
                    &mut rep,
                )?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(pred_res_tmp)),
                    pc_site: None,
                });
                let keep_jf = rep.len();
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::IfFalse(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(rem_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(3)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
                if let Some(cnt_loc) = removed_cnt_tmp {
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::GetLocal(cnt_loc)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PushI32(1)),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Add),
                        pc_site: None,
                    });
                    rep.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::PutLocal(cnt_loc)),
                        pc_site: None,
                    });
                }
                let after_rem = rep.len();
                rep[keep_jf].op = IrOp::Bytecode(Instruction::IfFalse(after_rem as u32));
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(i_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PushI32(1)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Sub),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutLocal(i_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Goto(loop_top as u32)),
                    pc_site: None,
                });
                let loop_end = rep.len();
                rep[exit_jf].op = IrOp::Bytecode(Instruction::IfFalse(loop_end as u32));
                shapes_emitted.push(format!("array2d-removeWhere-inline:{rem_name}"));
            }
            "truncate" | "removeAt" | "removeWhere" => {
                if arg_tmps.is_empty() {
                    return Ok(None);
                }
                let ah = if method_name == "removeWhere" {
                    TsTypeHint::Unknown
                } else {
                    TsTypeHint::Number
                };
                let (upd_name, upd_loc) = lift_inner_op(cache, &method_name, &[ah])?;
                let upd_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    upd_loc,
                    &upd_name,
                )?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(3)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
                shapes_emitted.push(format!("array2d-{method_name}:{upd_name}"));
            }
            "insert" | "swap" | "move" | "set" => {
                if arg_tmps.len() < 2 {
                    return Ok(None);
                }
                let second_h = if matches!(method_name.as_str(), "insert" | "set") {
                    TsTypeHint::Unknown
                } else {
                    TsTypeHint::Number
                };
                let (upd_name, upd_loc) =
                    lift_inner_op(cache, &method_name, &[TsTypeHint::Number, second_h])?;
                let upd_cv = bind_bundle_local_in_module_fn(
                    prog,
                    extra_closures,
                    mod_id,
                    fn_id,
                    upd_loc,
                    &upd_name,
                )?;
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetArg(0)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[0])),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(arg_tmps[1])),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Call(4)),
                    pc_site: None,
                });
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutArg(0)),
                    pc_site: None,
                });
                shapes_emitted.push(format!("array2d-{method_name}:{upd_name}"));
            }
            _ => return Ok(None),
        }

        // Dirty masks: `dom_id` (`ArrayElements(prefix_names)`), `outer_elem_dom_id` (`ArrayStructure` / `ArrayElements`),
        // `inner_elem_dom_id` (if `set`), `array_struct_flags_local`, and `__pui_notify_dirty_row`!
        let outer_wpath = ModelPath::ArrayElements(prefix_names.to_vec());
        let mask = dirty
            .domains
            .get(dom_id)
            .map(|d| d.write_mask_for([&outer_wpath]))
            .unwrap_or_default();
        append_dirty_mask_or_ir(
            prog,
            extra_closures,
            dirty_slots,
            mod_id,
            fn_id,
            dom_id,
            &mask,
            &mut rep,
        )?;
        if let Some(&outer_edom) = layout.elem_type_to_domain.get(&outer_elem_ty) {
            let p_struct = ModelPath::ArrayStructure(inner_names.clone());
            let p_elems = ModelPath::ArrayElements(inner_names);
            let emask = dirty
                .domains
                .get(outer_edom)
                .map(|d| {
                    if method_name == "set" {
                        d.write_mask_for([&p_elems])
                    } else {
                        d.write_mask_for([&p_struct, &p_elems])
                    }
                })
                .unwrap_or_default();
            append_dirty_mask_or_ir(
                prog,
                extra_closures,
                dirty_slots,
                mod_id,
                fn_id,
                outer_edom,
                &emask,
                &mut rep,
            )?;
        }
        if method_name == "set"
            && let Some(&inner_edom) = layout.elem_type_to_domain.get(&inner_elem_ty)
        {
            let f_all = ModelPath::Field(Vec::new());
            let imask = dirty
                .domains
                .get(inner_edom)
                .map(|d| d.write_mask_for([&f_all]))
                .unwrap_or_default();
            append_dirty_mask_or_ir(
                prog,
                extra_closures,
                dirty_slots,
                mod_id,
                fn_id,
                inner_edom,
                &imask,
                &mut rep,
            )?;
        }
        let struct_flag_bit: i32 = match method_name.as_str() {
            "pop" | "shift" | "clear" | "truncate" | "removeAt" | "removeWhere" => 1,
            "push" | "unshift" | "insert" => 2,
            _ => 0,
        };
        if struct_flag_bit != 0 {
            let sf_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                dirty_slots.array_struct_flags_local,
                "__pui_arr_sf",
            )?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(sf_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(struct_flag_bit)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::BitOr),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutVarRef(sf_cv)),
                pc_site: None,
            });
        }
        if dom_id == 0 {
            let (_, regs_loc) =
                dirty_slots.ensure_array_path_regions(prefix_names, cache.linker)?;
            let notify_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                dirty_slots.notify_dirty_row_local,
                "__pui_notify_dirty_row",
            )?;
            let regs_cv = bind_bundle_local_in_module_fn(
                prog,
                extra_closures,
                mod_id,
                fn_id,
                regs_loc,
                "__pui_arr_regs",
            )?;
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(notify_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetVarRef(regs_cv)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Call(2)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Drop),
                pc_site: None,
            });
        }
        if !is_dropped {
            if let Some(rt) = ret_tmp {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetLocal(rt)),
                    pc_site: None,
                });
            } else {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::Undefined),
                    pc_site: None,
                });
            }
        }
        return Ok(Some((stmt_end, rep)));
    }

    // ---- Case 2D-B: Nested array element write `d.f0...a[outer_idx].g0...b[inner_idx](.h0...hk)? = val` / `+=` / `++` ----
    enum Elem2dWriteMode {
        Direct {
            val_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        Compound {
            mod_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        Postfix {
            inc_op: Instruction,
            stmt_end: usize,
            has_drop: bool,
        },
        FieldDirect {
            leaf_names: Vec<String>,
            val_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        FieldCompound {
            leaf_keys: Vec<u32>,
            leaf_names: Vec<String>,
            last_kc: u32,
            mod_range: Range<usize>,
            stmt_end: usize,
            has_drop: bool,
        },
        FieldPostfix {
            leaf_keys: Vec<u32>,
            leaf_names: Vec<String>,
            last_kc: u32,
            inc_op: Instruction,
            stmt_end: usize,
            has_drop: bool,
        },
    }

    let parsed_2d_opt: Option<(Range<usize>, Elem2dWriteMode)> = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        if let Some(idx2_end) = find_n_values_end_until(ops, after_inner_arr, ops.len(), 1, |ie| {
            ie < ops.len()
                && matches!(
                    ops[ie].op,
                    IrOp::Bytecode(Instruction::GetArrayEl3 | Instruction::GetArrayEl)
                )
        }) {
            let idx2_range = after_inner_arr..idx2_end;
            if matches!(ops[idx2_end].op, IrOp::Bytecode(Instruction::GetArrayEl3)) {
                if idx2_end + 3 < ops.len()
                    && matches!(ops[idx2_end + 2].op, IrOp::Bytecode(Instruction::Perm4))
                    && matches!(
                        ops[idx2_end + 3].op,
                        IrOp::Bytecode(Instruction::PutArrayEl)
                    )
                    && let IrOp::Bytecode(
                        ref post_i @ (Instruction::PostInc | Instruction::PostDec),
                    ) = ops[idx2_end + 1].op
                {
                    let inc_op = if matches!(post_i, Instruction::PostInc) {
                        Instruction::Inc
                    } else {
                        Instruction::Dec
                    };
                    let hd = idx2_end + 4 < ops.len()
                        && matches!(ops[idx2_end + 4].op, IrOp::Bytecode(Instruction::Drop));
                    Some((
                        idx2_range,
                        Elem2dWriteMode::Postfix {
                            inc_op,
                            stmt_end: idx2_end + 4 + usize::from(hd),
                            has_drop: hd,
                        },
                    ))
                } else if let Some(mend) = find_compound_modify_end(ops, idx2_end + 1, true) {
                    let hd = mend + 2 < ops.len()
                        && matches!(ops[mend + 2].op, IrOp::Bytecode(Instruction::Drop));
                    Some((
                        idx2_range,
                        Elem2dWriteMode::Compound {
                            mod_range: (idx2_end + 1)..mend,
                            stmt_end: mend + 2 + usize::from(hd),
                            has_drop: hd,
                        },
                    ))
                } else {
                    None
                }
            } else {
                let mut p = idx2_end + 1;
                let mut l_keys = Vec::new();
                let mut l_names = Vec::new();
                while p < ops.len() {
                    if let IrOp::Bytecode(Instruction::GetField(kc)) = ops[p].op
                        && let Some(gn) = ir_const_string(func, kc)
                    {
                        l_keys.push(kc);
                        l_names.push(gn);
                        p += 1;
                    } else {
                        break;
                    }
                }
                if p < ops.len()
                    && let IrOp::Bytecode(Instruction::GetField2(last_kc)) = ops[p].op
                    && let Some(last_gn) = ir_const_string(func, last_kc)
                {
                    let mut full_lnames = l_names.clone();
                    full_lnames.push(last_gn);
                    if p + 3 < ops.len()
                        && matches!(ops[p + 2].op, IrOp::Bytecode(Instruction::Perm3))
                        && matches!(ops[p + 3].op, IrOp::Bytecode(Instruction::PutField(k)) if k == last_kc)
                        && let IrOp::Bytecode(
                            ref post_i @ (Instruction::PostInc | Instruction::PostDec),
                        ) = ops[p + 1].op
                    {
                        let inc_op = if matches!(post_i, Instruction::PostInc) {
                            Instruction::Inc
                        } else {
                            Instruction::Dec
                        };
                        let hd = p + 4 < ops.len()
                            && matches!(ops[p + 4].op, IrOp::Bytecode(Instruction::Drop));
                        Some((
                            idx2_range,
                            Elem2dWriteMode::FieldPostfix {
                                leaf_keys: l_keys,
                                leaf_names: full_lnames,
                                last_kc,
                                inc_op,
                                stmt_end: p + 4 + usize::from(hd),
                                has_drop: hd,
                            },
                        ))
                    } else if let Some(mend) = find_compound_modify_end(ops, p + 1, false)
                        && matches!(ops[mend + 1].op, IrOp::Bytecode(Instruction::PutField(k)) if k == last_kc)
                    {
                        let hd = mend + 2 < ops.len()
                            && matches!(ops[mend + 2].op, IrOp::Bytecode(Instruction::Drop));
                        Some((
                            idx2_range,
                            Elem2dWriteMode::FieldCompound {
                                leaf_keys: l_keys,
                                leaf_names: full_lnames,
                                last_kc,
                                mod_range: (p + 1)..mend,
                                stmt_end: mend + 2 + usize::from(hd),
                                has_drop: hd,
                            },
                        ))
                    } else {
                        None
                    }
                } else if let Some(vend) = find_n_values_end_until(ops, p, ops.len(), 1, |ve| {
                    ve + 1 < ops.len()
                        && matches!(ops[ve].op, IrOp::Bytecode(Instruction::Insert2))
                        && matches!(ops[ve + 1].op, IrOp::Bytecode(Instruction::PutField(_)))
                }) && let IrOp::Bytecode(Instruction::PutField(last_kc)) =
                    ops[vend + 1].op
                    && let Some(last_gn) = ir_const_string(func, last_kc)
                {
                    let mut full_lnames = l_names;
                    full_lnames.push(last_gn);
                    let hd = vend + 2 < ops.len()
                        && matches!(ops[vend + 2].op, IrOp::Bytecode(Instruction::Drop));
                    Some((
                        idx2_range,
                        Elem2dWriteMode::FieldDirect {
                            leaf_names: full_lnames,
                            val_range: p..vend,
                            stmt_end: vend + 2 + usize::from(hd),
                            has_drop: hd,
                        },
                    ))
                } else {
                    None
                }
            }
        } else if let Some(vend) =
            find_n_values_end_until(ops, after_inner_arr, ops.len(), 2, |ve| {
                ve + 1 < ops.len()
                    && matches!(ops[ve].op, IrOp::Bytecode(Instruction::Insert3))
                    && matches!(ops[ve + 1].op, IrOp::Bytecode(Instruction::PutArrayEl))
            })
            && let Some(parts) = split_balanced_arg_slices(ops, after_inner_arr..vend, 2)
        {
            let hd = vend + 2 < ops.len()
                && matches!(ops[vend + 2].op, IrOp::Bytecode(Instruction::Drop));
            Some((
                parts[0].clone(),
                Elem2dWriteMode::Direct {
                    val_range: parts[1].clone(),
                    stmt_end: vend + 2 + usize::from(hd),
                    has_drop: hd,
                },
            ))
        } else {
            None
        }
    };

    let Some((inner_idx_range, mode_2d)) = parsed_2d_opt else {
        return Ok(None);
    };

    let outer_idx_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
    let inner_idx_tmp = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
    let tmp_val = alloc_ir_temp_local(&mut prog.modules[mod_id].tree.functions[fn_id])?;
    let mut rep = Vec::new();
    push_relocated_slice(
        &mut rep,
        &prog.modules[mod_id].tree.functions[fn_id].ops,
        outer_idx_range,
    );
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::PutLocal(outer_idx_tmp)),
        pc_site: None,
    });
    push_relocated_slice(
        &mut rep,
        &prog.modules[mod_id].tree.functions[fn_id].ops,
        inner_idx_range,
    );
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::PutLocal(inner_idx_tmp)),
        pc_site: None,
    });

    let (stmt_end, has_drop, leaf_field_chain) = match mode_2d {
        Elem2dWriteMode::Direct {
            val_range,
            stmt_end,
            has_drop,
        } => {
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                val_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, Vec::new())
        }
        Elem2dWriteMode::Compound {
            mod_range,
            stmt_end,
            has_drop,
        } => {
            emit_2d_arr_get(&mut rep, outer_idx_tmp);
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(inner_idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                mod_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, Vec::new())
        }
        Elem2dWriteMode::Postfix {
            inc_op,
            stmt_end,
            has_drop,
        } => {
            emit_2d_arr_get(&mut rep, outer_idx_tmp);
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(inner_idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(inc_op),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, Vec::new())
        }
        Elem2dWriteMode::FieldDirect {
            leaf_names,
            val_range,
            stmt_end,
            has_drop,
        } => {
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                val_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, leaf_names)
        }
        Elem2dWriteMode::FieldCompound {
            leaf_keys,
            leaf_names,
            last_kc,
            mod_range,
            stmt_end,
            has_drop,
        } => {
            emit_2d_arr_get(&mut rep, outer_idx_tmp);
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(inner_idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            for &lk in &leaf_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(lk)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(last_kc)),
                pc_site: None,
            });
            push_relocated_slice(
                &mut rep,
                &prog.modules[mod_id].tree.functions[fn_id].ops,
                mod_range,
            );
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, leaf_names)
        }
        Elem2dWriteMode::FieldPostfix {
            leaf_keys,
            leaf_names,
            last_kc,
            inc_op,
            stmt_end,
            has_drop,
        } => {
            emit_2d_arr_get(&mut rep, outer_idx_tmp);
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetLocal(inner_idx_tmp)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArrayEl),
                pc_site: None,
            });
            for &lk in &leaf_keys {
                rep.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::GetField(lk)),
                    pc_site: None,
                });
            }
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetField(last_kc)),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(inc_op),
                pc_site: None,
            });
            rep.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PutLocal(tmp_val)),
                pc_site: None,
            });
            (stmt_end, has_drop, leaf_names)
        }
    };

    let (elem_upd_name, elem_upd_loc) = cache.ensure_array_elem_field_setter(
        &outer_elem_ty,
        &inner_names,
        &leaf_field_chain,
        mod_id,
        span,
    )?;
    let (upd_name, upd_loc) = cache.wrap_updater_at_array_elem(
        slice_ty,
        prefix_names,
        &elem_upd_name,
        elem_upd_loc,
        &[TsTypeHint::Number, TsTypeHint::Unknown],
        mod_id,
        span,
    )?;
    let upd_cv =
        bind_bundle_local_in_module_fn(prog, extra_closures, mod_id, fn_id, upd_loc, &upd_name)?;

    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetVarRef(upd_cv)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetArg(0)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetLocal(inner_idx_tmp)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetLocal(tmp_val)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::Call(4)),
        pc_site: None,
    });
    rep.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::PutArg(0)),
        pc_site: None,
    });

    let outer_wpath = ModelPath::ArrayElements(prefix_names.to_vec());
    let mask = dirty
        .domains
        .get(dom_id)
        .map(|d| d.write_mask_for([&outer_wpath]))
        .unwrap_or_default();
    append_dirty_mask_or_ir(
        prog,
        extra_closures,
        dirty_slots,
        mod_id,
        fn_id,
        dom_id,
        &mask,
        &mut rep,
    )?;
    if let Some(&outer_edom) = layout.elem_type_to_domain.get(&outer_elem_ty) {
        let p_elems = ModelPath::ArrayElements(inner_names);
        let emask = dirty
            .domains
            .get(outer_edom)
            .map(|d| d.write_mask_for([&p_elems]))
            .unwrap_or_default();
        append_dirty_mask_or_ir(
            prog,
            extra_closures,
            dirty_slots,
            mod_id,
            fn_id,
            outer_edom,
            &emask,
            &mut rep,
        )?;
    }
    if let Some(&inner_edom) = layout.elem_type_to_domain.get(&inner_elem_ty) {
        let fpath = ModelPath::Field(leaf_field_chain);
        let imask = dirty
            .domains
            .get(inner_edom)
            .map(|d| d.write_mask_for([&fpath]))
            .unwrap_or_default();
        append_dirty_mask_or_ir(
            prog,
            extra_closures,
            dirty_slots,
            mod_id,
            fn_id,
            inner_edom,
            &imask,
            &mut rep,
        )?;
    }
    if dom_id == 0 {
        let (_, regs_loc) = dirty_slots.ensure_array_path_regions(prefix_names, cache.linker)?;
        let notify_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            dirty_slots.notify_dirty_row_local,
            "__pui_notify_dirty_row",
        )?;
        let regs_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            fn_id,
            regs_loc,
            "__pui_arr_regs",
        )?;
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(notify_cv)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(regs_cv)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(outer_idx_tmp)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(2)),
            pc_site: None,
        });
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Drop),
            pc_site: None,
        });
    }
    if !has_drop {
        rep.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetLocal(tmp_val)),
            pc_site: None,
        });
    }
    shapes_emitted.push(format!("array2d-with:{upd_name}"));
    Ok(Some((stmt_end, rep)))
}

fn install_tx_export_in_module_root(
    prog: &mut LinkedProgram,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    body_fn_id: FunctionId,
    tx: &crate::engine::compiler::ui::module_graph::LinkedTx,
    compiled_fn_bundle_local: u16,
    compiled_fn_name: &str,
) -> Result<(), String> {
    let rt_mid = prog
        .runtime_index_module
        .ok_or_else(|| "missing runtime index module".to_owned())?;
    let set_tx_id_sym = prog.modules[rt_mid]
        .value_exports
        .get("__pui_setCompiledTxId")
        .copied();
    let _ = set_tx_id_sym;

    // Find the child constant index `c_idx` of `body_fn_id` on `prog.modules[mod_id].tree.functions[0]`!
    let child_c_idx = prog.modules[mod_id].tree.functions[0]
        .constants
        .iter()
        .position(|c| matches!(c, crate::engine::compiler::model::ir::IrConstant::Child(fid) if *fid == body_fn_id))
        .ok_or_else(|| format!("tx body function {body_fn_id} not a direct child of module root"))?
        as u32;

    let out_cv = bind_bundle_local_in_module_fn(
        prog,
        extra_closures,
        mod_id,
        0,
        compiled_fn_bundle_local,
        compiled_fn_name,
    )?;

    // Also find `tx`'s own module-root storage (closure or local) so we can stamp `__puiTxId = tx.tx_id` on the JS `tx` callable!
    let tx_read_op = prog.modules[mod_id]
        .closure_to_canonical_binding
        .iter()
        .find_map(|(&cv_i, &(m, b))| {
            (m == mod_id && b == tx.binding_id).then_some(Instruction::GetVarRef(cv_i))
        })
        .or_else(|| {
            prog.modules[mod_id].tree.functions[0]
                .bindings
                .get(tx.binding_id)
                .and_then(|b| match b.storage {
                    BindingStorage::Local(loc_i) => Some(Instruction::GetLocal(loc_i)),
                    _ => None,
                })
        });

    let root_ops = &mut prog.modules[mod_id].tree.functions[0].ops;
    // Insert right before the trailing `Undefined; Return` of `functions[0]`
    let insert_at = if root_ops.len() >= 2
        && matches!(
            (
                &root_ops[root_ops.len() - 2].op,
                &root_ops[root_ops.len() - 1].op
            ),
            (
                IrOp::Bytecode(Instruction::Undefined),
                IrOp::Bytecode(Instruction::Return)
            )
        ) {
        root_ops.len() - 2
    } else {
        root_ops.len()
    };

    let mut tail = Vec::new();
    tail.push(SpannedIrOp {
        op: IrOp::MakeClosure(child_c_idx),
        pc_site: None,
    });
    tail.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::PutVarRef(out_cv)),
        pc_site: None,
    });

    if let Some(get_tx_insn) = tx_read_op {
        let prop_c = ensure_ir_string_const(
            &mut prog.modules[mod_id].tree.functions[0],
            JsString::from_static("__puiTxId"),
        )
        .map_err(|e| e.to_string())?;
        tail.push(SpannedIrOp {
            op: IrOp::Bytecode(get_tx_insn),
            pc_site: None,
        });
        tail.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PushI32(i32::from(tx.tx_id))),
            pc_site: None,
        });
        tail.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutField(prop_c)),
            pc_site: None,
        });
    }

    ForwardIrBuilder::replace_range_once(
        &mut prog.modules[mod_id].tree.functions[0],
        insert_at..insert_at,
        tail,
        false,
    )
    .map_err(|e| e.to_string())?;

    Ok(())
}

fn clone_non_child_ir_constants(src: &[IrConstant]) -> Vec<IrConstant> {
    use crate::engine::value::PrimitiveValue;
    src.iter()
        .map(|c| match c {
            IrConstant::Primitive(v) => IrConstant::Primitive(v.clone()),
            IrConstant::AtomString(s) => IrConstant::AtomString(s.clone()),
            IrConstant::RegExp { pattern, program } => IrConstant::RegExp {
                pattern: pattern.clone(),
                program: program.clone(),
            },
            IrConstant::TemplateObject(t) => IrConstant::TemplateObject(Box::new(
                crate::engine::compiler::model::ir::TemplateSite {
                    cooked: t.cooked.clone(),
                    raw: t.raw.clone(),
                },
            )),
            IrConstant::Child(_) => IrConstant::Primitive(PrimitiveValue::Int(0)),
        })
        .collect()
}

fn insn_local_slot(insn: &Instruction) -> Option<(u16, bool)> {
    match *insn {
        Instruction::GetLocal(l)
        | Instruction::GetLocalCheck(l)
        | Instruction::ReturnDerived(l) => Some((l, false)),
        Instruction::PutLocal(l)
        | Instruction::PutLocalCheck(l)
        | Instruction::SetLocal(l)
        | Instruction::SetLocalCheck(l)
        | Instruction::InitializeLocal(l)
        | Instruction::SetLocalUninitialized(l)
        | Instruction::CloseLocal(l)
        | Instruction::InitializeDerivedLocal(l) => Some((l, true)),
        _ => None,
    }
}

fn remap_insn_local(insn: &mut Instruction, map: &BTreeMap<u16, u16>) {
    match insn {
        Instruction::GetLocal(l)
        | Instruction::GetLocalCheck(l)
        | Instruction::PutLocal(l)
        | Instruction::PutLocalCheck(l)
        | Instruction::SetLocal(l)
        | Instruction::SetLocalCheck(l)
        | Instruction::InitializeLocal(l)
        | Instruction::SetLocalUninitialized(l)
        | Instruction::CloseLocal(l)
        | Instruction::InitializeDerivedLocal(l)
        | Instruction::ReturnDerived(l) => {
            if let Some(&nl) = map.get(l) {
                *l = nl;
            }
        }
        _ => {}
    }
}

/// Automatically split an oversized sequential multi-statement `TreeUniqueInOut` transaction
/// (`> 600` ops or `> 255` registers) at self-contained top-level statement boundaries (`C3`).
/// Single giant expressions/loops without internal safe boundaries stay unsplit so `PUI802` fires.
fn try_auto_split_oversized_tx(
    prog: &mut LinkedProgram,
    cache: &mut UpdaterCache<'_>,
    extra_closures: &mut BTreeMap<ModuleId, Vec<(u16, ModuleClosureTarget)>>,
    mod_id: ModuleId,
    fn_id: FunctionId,
    tx_idx: usize,
    tx: &crate::engine::compiler::ui::module_graph::LinkedTx,
    slice_ty: &ModelType,
    compiled_fn_name: &str,
    bc_pre: usize,
    reg_pre: usize,
    split_functions: &mut Vec<SplitFunctionRecord>,
) -> Result<(), String> {
    let (body_start, body_end, safe_bounds, prologue_locals, param_cnt) = {
        let func = &prog.modules[mod_id].tree.functions[fn_id];
        let ops = &func.ops;
        let mut b_start = ops
            .iter()
            .position(|s| matches!(s.op, IrOp::ParameterInitializationEnd))
            .map_or(0, |p| p + 1);
        while b_start < ops.len() && matches!(ops[b_start].op, IrOp::EnterScope(_)) {
            b_start += 1;
        }
        if ops.len() < b_start + 4
            || !matches!(
                (&ops[ops.len() - 2].op, &ops[ops.len() - 1].op),
                (
                    IrOp::Bytecode(Instruction::GetArg(0)),
                    IrOp::Bytecode(Instruction::Return)
                )
            )
        {
            return Ok(());
        }
        let mut b_end = ops.len() - 2;
        while b_end > b_start && matches!(ops[b_end - 1].op, IrOp::LeaveScope(_) | IrOp::UiMark(_))
        {
            b_end -= 1;
        }
        if b_end <= b_start + 2 {
            return Ok(());
        }
        if !func.has_simple_parameter_list || func.rest_parameter.is_some() {
            return Ok(());
        }

        let mut prol_locs = std::collections::BTreeSet::new();
        for sop in &ops[..b_start] {
            if let IrOp::Bytecode(insn) = &sop.op
                && let Some((l, _)) = insn_local_slot(insn)
            {
                prol_locs.insert(l);
            }
        }

        let mut h: i32 = 0;
        let mut scope_d: i32 = 0;
        let mut depth_zero_after: Vec<usize> = Vec::new();
        let mut jump_spans: Vec<(usize, usize)> = Vec::new();
        let mut body_written_locals = std::collections::BTreeSet::new();
        let mut local_intervals: BTreeMap<u16, (usize, usize)> = BTreeMap::new();

        for (idx, sop) in ops.iter().enumerate().take(b_end).skip(b_start) {
            match &sop.op {
                IrOp::UiMark(_) => {}
                IrOp::EnterScope(_) => scope_d += 1,
                IrOp::LeaveScope(_) => scope_d -= 1,
                IrOp::PushConstant(_) => h += 1,
                IrOp::MakeClosure(_) => return Ok(()),
                IrOp::Bytecode(insn) => {
                    if matches!(
                        insn,
                        Instruction::Return
                            | Instruction::ReturnDerived(_)
                            | Instruction::Throw
                            | Instruction::PutArg(1..)
                            | Instruction::SetArg(1..)
                    ) {
                        return Ok(());
                    }
                    if let Some((l, is_write)) = insn_local_slot(insn) {
                        if is_write
                            && !matches!(
                                insn,
                                Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_)
                            )
                        {
                            body_written_locals.insert(l);
                        }
                        if !matches!(
                            insn,
                            Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_)
                        ) {
                            let entry = local_intervals.entry(l).or_insert((idx, idx));
                            entry.0 = entry.0.min(idx);
                            entry.1 = entry.1.max(idx);
                        }
                    }
                    let Some((pops, pushes, jt)) = insn_stack_effect(insn) else {
                        return Ok(());
                    };
                    if h - pops < 0 {
                        return Ok(());
                    }
                    h = h - pops + pushes;
                    if let Some(t) = jt {
                        let tu = t as usize;
                        if tu < b_start || tu > b_end {
                            return Ok(());
                        }
                        jump_spans.push((idx.min(tu), (idx + 1).max(tu)));
                    }
                }
                _ => return Ok(()),
            }
            if h == 0 && scope_d == 0 {
                depth_zero_after.push(idx + 1);
            }
        }
        if h != 0 || scope_d != 0 {
            return Ok(());
        }

        // Filter `depth_zero_after` to positions crossed by NO jump and NO body-written local interval!
        let mut bounds = vec![b_start];
        for pos in depth_zero_after {
            if pos <= b_start || pos > b_end {
                continue;
            }
            let jump_crosses = jump_spans.iter().any(|&(lo, hi)| lo < pos && pos < hi);
            if jump_crosses {
                continue;
            }
            let local_crosses = body_written_locals.iter().any(|l| {
                local_intervals
                    .get(l)
                    .is_some_and(|&(lo, hi)| lo < pos && pos <= hi)
            });
            if local_crosses {
                continue;
            }
            if bounds.last().copied() != Some(pos) {
                bounds.push(pos);
            }
        }
        if bounds.last().copied() != Some(b_end) {
            return Ok(());
        }
        (b_start, b_end, bounds, prol_locs, func.parameters.len())
    };

    if safe_bounds.len() < 3 {
        // Fewer than 2 independent statement segments -> cannot split!
        return Ok(());
    }

    // Count cumulative bytecode ops at each safe boundary
    let cum_bc: Vec<usize> = {
        let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
        let mut out = Vec::with_capacity(safe_bounds.len());
        let mut acc = 0usize;
        let mut prev = safe_bounds[0];
        out.push(0);
        for &b in &safe_bounds[1..] {
            acc += ops[prev..b]
                .iter()
                .filter(|s| matches!(s.op, IrOp::Bytecode(_) | IrOp::PushConstant(_)))
                .count();
            out.push(acc);
            prev = b;
        }
        out
    };
    let total_body_bc = *cum_bc.last().unwrap_or(&0);
    let target_parts = bc_pre.div_ceil(450).max(reg_pre.div_ceil(180)).max(2);
    let ideal_step = total_body_bc.div_ceil(target_parts).max(1);

    let mut chunks: Vec<(usize, usize)> = Vec::new();
    let mut cur_bi = 0usize;
    while cur_bi + 1 < safe_bounds.len() {
        let start_bc = cum_bc[cur_bi];
        let rem_parts = target_parts.saturating_sub(chunks.len());
        let next_bi = if rem_parts <= 1 && (total_body_bc - start_bc) <= 560 {
            safe_bounds.len() - 1
        } else {
            let want_bc = start_bc + ideal_step;
            let mut best = cur_bi + 1;
            for (cand, &bc) in cum_bc
                .iter()
                .enumerate()
                .take(safe_bounds.len())
                .skip(cur_bi + 1)
            {
                if bc - start_bc > 560 {
                    break;
                }
                best = cand;
                if bc >= want_bc && cand + 1 < safe_bounds.len() {
                    break;
                }
            }
            best
        };
        let chunk_bc = cum_bc[next_bi] - start_bc;
        if chunk_bc > 560 {
            // Single indivisible statement exceeds budget -> let `PUI802` report it!
            return Ok(());
        }
        chunks.push((safe_bounds[cur_bi], safe_bounds[next_bi]));
        cur_bi = next_bi;
    }

    if chunks.len() < 2 {
        return Ok(());
    }

    // Snapshot immutable template pieces of `fn_id`
    let (
        parent_link,
        fn_kind,
        fn_source,
        fn_params,
        fn_param_names,
        fn_strict,
        fn_string_constants,
        fn_closures,
        fn_param_hints,
        fn_ret_hint,
        orig_locals,
    ) = {
        let f = &prog.modules[mod_id].tree.functions[fn_id];
        (
            f.parent,
            f.kind,
            f.source.clone(),
            f.parameters.clone(),
            f.parameter_names.clone(),
            f.strict,
            f.string_constants.clone(),
            f.closure_variables.clone(),
            f.ts_param_hints.clone(),
            f.ts_return_hint,
            f.locals.clone(),
        )
    };

    let mut part_bundle_refs: Vec<(String, u16)> = Vec::with_capacity(chunks.len());
    for (p_idx, &(c_start, c_end)) in chunks.iter().enumerate() {
        let part_name = format!("{compiled_fn_name}_part{}", p_idx + 1);
        let mut used_locals = prologue_locals.clone();
        {
            let ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            for sop in &ops[c_start..c_end] {
                if let IrOp::Bytecode(insn) = &sop.op
                    && let Some((l, _)) = insn_local_slot(insn)
                {
                    used_locals.insert(l);
                }
            }
        }
        if param_cnt + used_locals.len() > 250 {
            return Ok(());
        }
        let mut loc_remap = BTreeMap::new();
        let mut compact_locals = Vec::with_capacity(used_locals.len());
        let fallback_name = fn_param_names
            .first()
            .copied()
            .or_else(|| orig_locals.first().copied())
            .unwrap_or_else(|| prog.modules[mod_id].tree.names.intern("__pui_tmp"));
        for old_l in used_locals {
            let nl = compact_locals.len() as u16;
            loc_remap.insert(old_l, nl);
            let nm = orig_locals
                .get(usize::from(old_l))
                .copied()
                .unwrap_or(fallback_name);
            compact_locals.push(nm);
        }

        let part_name_id = prog.modules[mod_id].tree.names.intern(&part_name);
        let opts = FunctionIrOptions {
            function_name: Some(part_name_id),
            private_name_binding: false,
            class_constructor: false,
            derived_class_constructor: false,
            parameters: fn_params.clone(),
            defined_argument_count: fn_params.len(),
            has_simple_parameter_list: true,
            rest_parameter: None,
            strict: fn_strict,
            super_capabilities: SuperCapabilities::NONE,
        };
        let mut part_fn = FunctionIr::new(
            parent_link,
            if matches!(fn_kind, FunctionKind::Arrow) {
                FunctionKind::Arrow
            } else {
                FunctionKind::Ordinary
            },
            fn_source.clone(),
            opts,
            &mut prog.modules[mod_id].tree.names,
        )
        .map_err(|e| e.to_string())?;
        part_fn.body_parsed = true;
        part_fn.function_hoists_installed = true;
        part_fn.pseudo_binding_prologues_installed = true;
        part_fn.parameter_names = fn_param_names.clone();
        part_fn.locals = compact_locals;
        part_fn.constants =
            clone_non_child_ir_constants(&prog.modules[mod_id].tree.functions[fn_id].constants);
        part_fn.string_constants = fn_string_constants.clone();
        part_fn.closure_variables = fn_closures.clone();
        part_fn.ts_param_hints = fn_param_hints.clone();
        part_fn.ts_return_hint = fn_ret_hint;

        let mut p_ops = Vec::with_capacity(body_start + (c_end - c_start) + 2);
        {
            let src_ops = &prog.modules[mod_id].tree.functions[fn_id].ops;
            for sop in &src_ops[..body_start] {
                let mut cloned = clone_spanned_ir_op(sop);
                if let IrOp::Bytecode(ref mut insn) = cloned.op {
                    remap_insn_local(insn, &loc_remap);
                }
                p_ops.push(cloned);
            }
            for sop in &src_ops[c_start..c_end] {
                if matches!(
                    sop.op,
                    IrOp::Bytecode(
                        Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_)
                    )
                ) {
                    // Omit TDZ/close markers for locals from other chunks; keep jump indices exact via Nop!
                    p_ops.push(SpannedIrOp {
                        op: IrOp::Bytecode(Instruction::Nop),
                        pc_site: sop.pc_site,
                    });
                    continue;
                }
                let mut cloned = clone_spanned_ir_op(sop);
                if let IrOp::Bytecode(ref mut insn) = cloned.op {
                    remap_insn_local(insn, &loc_remap);
                    if let Some(t) = instruction_jump_target_mut(insn) {
                        let old_t = *t as usize;
                        if old_t >= c_start && old_t <= c_end {
                            *t = (body_start + (old_t - c_start)) as u32;
                        }
                    }
                }
                p_ops.push(cloned);
            }
        }
        p_ops.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetArg(0)),
            pc_site: None,
        });
        p_ops.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Return),
            pc_site: None,
        });
        part_fn.ops = p_ops;

        let part_fid = prog.modules[mod_id].tree.functions.len();
        prog.modules[mod_id].tree.functions.push(Box::new(part_fn));
        let child_c_idx = prog.modules[mod_id].tree.functions[0].constants.len() as u32;
        prog.modules[mod_id].tree.functions[0]
            .constants
            .push(IrConstant::Child(part_fid));

        let part_bundle_loc =
            cache
                .linker
                .bundle
                .alloc_local(Some(&part_name), false, false, TsTypeHint::Unknown)?;
        let out_root_cv = bind_bundle_local_in_module_fn(
            prog,
            extra_closures,
            mod_id,
            0,
            part_bundle_loc,
            &part_name,
        )?;
        let insert_at = {
            let r_ops = &prog.modules[mod_id].tree.functions[0].ops;
            if r_ops.len() >= 2
                && matches!(
                    (&r_ops[r_ops.len() - 2].op, &r_ops[r_ops.len() - 1].op),
                    (
                        IrOp::Bytecode(Instruction::Undefined),
                        IrOp::Bytecode(Instruction::Return)
                    )
                )
            {
                r_ops.len() - 2
            } else {
                r_ops.len()
            }
        };
        ForwardIrBuilder::replace_range_once(
            &mut prog.modules[mod_id].tree.functions[0],
            insert_at..insert_at,
            vec![
                SpannedIrOp {
                    op: IrOp::MakeClosure(child_c_idx),
                    pc_site: None,
                },
                SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::PutVarRef(out_root_cv)),
                    pc_site: None,
                },
            ],
            false,
        )
        .map_err(|e| e.to_string())?;

        if prog.reachable_txs.contains(&tx_idx) && slice_ty.is_linear_heap() {
            cache
                .obligations
                .push((part_name.clone(), mod_id, tx.span, true));
        }
        part_bundle_refs.push((part_name, part_bundle_loc));
    }

    // Replace `body_start..body_end` in `fn_id` with sequential `TreeUniqueInOut` `CallLinear` calls!
    let mut seq_ops = Vec::with_capacity(part_bundle_refs.len() * (param_cnt + 3));
    for (p_name, p_loc) in &part_bundle_refs {
        let p_cv =
            bind_bundle_local_in_module_fn(prog, extra_closures, mod_id, fn_id, *p_loc, p_name)?;
        seq_ops.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::GetVarRef(p_cv)),
            pc_site: None,
        });
        for a in 0..param_cnt {
            seq_ops.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::GetArg(a as u16)),
                pc_site: None,
            });
        }
        seq_ops.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(param_cnt as u16)),
            pc_site: None,
        });
        seq_ops.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PutArg(0)),
            pc_site: None,
        });
    }
    ForwardIrBuilder::replace_range_once(
        &mut prog.modules[mod_id].tree.functions[fn_id],
        body_start..body_end,
        seq_ops,
        false,
    )
    .map_err(|e| e.to_string())?;

    // Compact `fn_id`'s locals down to only those used in `0..body_start`
    {
        let mut parent_remap = BTreeMap::new();
        let mut parent_locals = Vec::with_capacity(prologue_locals.len());
        let fallback_name = fn_param_names
            .first()
            .copied()
            .or_else(|| orig_locals.first().copied())
            .unwrap_or_else(|| prog.modules[mod_id].tree.names.intern("__pui_tmp"));
        for old_l in &prologue_locals {
            let nl = parent_locals.len() as u16;
            parent_remap.insert(*old_l, nl);
            parent_locals.push(
                orig_locals
                    .get(usize::from(*old_l))
                    .copied()
                    .unwrap_or(fallback_name),
            );
        }
        let func = &mut prog.modules[mod_id].tree.functions[fn_id];
        for sop in &mut func.ops[..body_start] {
            if let IrOp::Bytecode(ref mut insn) = sop.op {
                remap_insn_local(insn, &parent_remap);
            }
        }
        func.locals = parent_locals;
    }

    split_functions.push(SplitFunctionRecord {
        original_name: tx.local_name.clone(),
        part_count: part_bundle_refs.len(),
        reason: format!(
            "exceeded single-function Perceus budget ({bc_pre} ops, {reg_pre} regs); split into {} sequential parts",
            part_bundle_refs.len()
        ),
    });

    Ok(())
}

// ============================================================================
// Synthesize `__pui_step_one` and `__pui_app_step` (`TreeUniqueInOut`)
// ============================================================================

type SynthesizedStepPipeline = (u16, Vec<(u16, u32)>, Vec<OwnershipObligation>);

/// Synthesize lens dispatch wrappers, `__pui_step_one(model, slot)` (`TreeUniqueInOut`),
/// and `__pui_app_step(model)` (`TreeUniqueInOut`) after `view.rs` has populated `LensRegistry`!
#[allow(clippy::too_many_arguments)]
pub(crate) fn synthesize_step_pipeline(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    dirty_slots: &mut DirtyRuntimeSlots,
    tx_out: &CompiledTransactions,
    lenses: &LensRegistry,
    linker: &mut ModuleIrLinker,
    links: &BundleModuleLinks,
) -> Result<SynthesizedStepPipeline, String> {
    let schemas = layout.shared_ts_schemas();
    let root_ty = layout
        .root_type
        .clone()
        .unwrap_or(ModelType::PermissivePlain);
    let root_hint = layout.ts_hint_for(&root_ty);
    let mut fn_inits = Vec::new();
    let mut obligations = Vec::new();
    let entry_mod = prog.entry_module;
    let entry_span = prog.app.as_ref().map_or_else(Span::default, |a| a.span);

    let mut cache = UpdaterCache::new(layout, schemas.clone(), linker);

    // Framework queue & fx helpers
    let queue_size_loc = links.lookup_framework_export(prog, "__pui_queueSize")?;
    let pop_fast_root0_loc = links.lookup_framework_export(prog, "__pui_popFastRoot0")?;
    let cost_loc = links.lookup_framework_export(prog, "__pui_COST")?;
    let record_msgs_loc = links.lookup_framework_export(prog, "__pui_recordMessages")?;
    let record_dropped_loc =
        links.lookup_framework_export(prog, "__pui_recordDroppedRowMessage")?;
    let pop_slot_loc = links.lookup_framework_export(prog, "__pui_popMessageSlot")?;
    let slot_tx_loc = links.lookup_framework_export(prog, "__pui_slotTxId")?;
    let slot_lens_loc = links.lookup_framework_export(prog, "__pui_slotLensId")?;
    let slot_rkn_loc = links.lookup_framework_export(prog, "__pui_slotRowKeyNum")?;
    let slot_rks_loc = links.lookup_framework_export(prog, "__pui_slotRowKeyStr")?;
    let slot_as_loc = links.lookup_framework_export(prog, "__pui_slotArgStart")?;
    let slot_ac_loc = links.lookup_framework_export(prog, "__pui_slotArgCount")?;
    let read_num_loc = links.lookup_framework_export(prog, "__pui_readArgNum")?;
    let read_bool_loc = links.lookup_framework_export(prog, "__pui_readArgBool")?;
    let read_str_loc = links.lookup_framework_export(prog, "__pui_readArgStr")?;
    let unflatten_loc = links.lookup_framework_export(prog, "__pui_unflattenMessageArgs")?;
    let compact_q_loc = links.lookup_framework_export(prog, "__pui_compactQueueIfEmpty")?;
    let fx_begin_loc = links.lookup_framework_export(prog, "__pui_fxBeginTx")?;
    let fx_commit_loc = links.lookup_framework_export(prog, "__pui_fxCommitTx")?;
    let fx_outlet_loc = links.lookup_framework_export(prog, "kernelFxOutlet")?;

    // Synthesize `(tx_idx, lens_id) -> (dispatch_fn_name, dispatch_fn_loc)` for non-root lenses
    let mut lens_tx_wrappers: BTreeMap<(usize, u16), (String, u16)> = BTreeMap::new();
    for lens in &lenses.lenses {
        if lens.lens_id == 0 {
            continue;
        }
        for txm in &tx_out.txs {
            if !prog.reachable_txs.contains(&txm.tx_idx) || txm.slice_type != lens.slice_type {
                continue;
            }
            let total_extra = txm.user_arg_shapes.len() + usize::from(txm.has_fx_param);
            let extra_hints = vec![TsTypeHint::Unknown; total_extra];
            match &lens.kind {
                LensKind::Root => {}
                LensKind::StructPath(chain) => {
                    let (wn, wl) = cache.wrap_updater_along_struct_chain(
                        &root_ty,
                        chain,
                        &txm.compiled_fn_name,
                        txm.compiled_fn_local,
                        &extra_hints,
                        entry_mod,
                        entry_span,
                    )?;
                    lens_tx_wrappers.insert((txm.tx_idx, lens.lens_id), (wn, wl));
                }
                LensKind::ArrayRowByKey {
                    arr_chain,
                    key_field,
                    is_string_key,
                } => {
                    let arr_ty = layout
                        .resolve_field_chain(&root_ty, arr_chain)
                        .unwrap_or_else(|| ModelType::Array(Box::new(lens.slice_type.clone())));
                    let arr_hint = layout.ts_hint_for(&arr_ty);
                    let (_, regs_loc) =
                        dirty_slots.ensure_array_path_regions(arr_chain, cache.linker)?;

                    // 1-step array row-by-key updater: `(arr, rowKey, u1..uK, [fx]) => arr`
                    let uid = cache.next_uid;
                    cache.next_uid += 1;
                    let rk_name = format!("__pui_rowkey_{uid}_tx{}", txm.tx_id);
                    let mut rb = StackFnBuilder::new(Some(&rk_name));
                    rb.add_param("arr", arr_hint)?;
                    rb.add_param(
                        "rk",
                        if *is_string_key {
                            TsTypeHint::Primitive
                        } else {
                            TsTypeHint::Number
                        },
                    )?;
                    for i in 0..total_extra {
                        rb.add_param(&format!("a{i}"), TsTypeHint::Unknown)?;
                    }
                    rb.set_return_hint(arr_hint);

                    let i_loc = rb.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
                    let n_loc = rb.alloc_local(Some("n"), false, false, TsTypeHint::Number)?;
                    let matched_loc =
                        rb.alloc_local(Some("mIdx"), false, false, TsTypeHint::Number)?;
                    rb.push_i32(-1);
                    rb.emit(Instruction::PutLocal(matched_loc));
                    rb.push_i32(0);
                    rb.emit(Instruction::PutLocal(i_loc));
                    rb.emit(Instruction::GetArg(0));
                    rb.get_field("length")?;
                    rb.emit(Instruction::PutLocal(n_loc));

                    let top = rb.new_label();
                    let found_lbl = rb.new_label();
                    let done_scan = rb.new_label();
                    rb.bind_label(top)?;
                    rb.emit(Instruction::GetLocal(i_loc));
                    rb.emit(Instruction::GetLocal(n_loc));
                    rb.emit(Instruction::Lt);
                    rb.emit_jump(JumpOp::IfFalse, done_scan);

                    rb.emit(Instruction::GetArg(0));
                    rb.emit(Instruction::GetLocal(i_loc));
                    rb.emit(Instruction::GetArrayEl);
                    rb.get_field(key_field)?;
                    rb.emit(Instruction::GetArg(1));
                    rb.emit(Instruction::StrictEq);
                    rb.emit_jump(JumpOp::IfTrue, found_lbl);

                    rb.emit(Instruction::GetLocal(i_loc));
                    rb.push_i32(1);
                    rb.emit(Instruction::Add);
                    rb.emit(Instruction::PutLocal(i_loc));
                    rb.emit_jump(JumpOp::Goto, top);

                    rb.bind_label(found_lbl)?;
                    rb.emit(Instruction::GetLocal(i_loc));
                    rb.emit(Instruction::PutLocal(matched_loc));

                    rb.bind_label(done_scan)?;
                    let has_match = rb.new_label();
                    rb.emit(Instruction::GetLocal(matched_loc));
                    rb.push_i32(0);
                    rb.emit(Instruction::Gte);
                    rb.emit_jump(JumpOp::IfTrue, has_match);

                    // Stale row key (row deleted earlier in same tick): record dropped row message & return `arr` untouched!
                    let drop_cv = rb.capture_parent_local(
                        record_dropped_loc,
                        "__pui_recordDroppedRowMessage",
                        false,
                        false,
                    )?;
                    rb.emit(Instruction::GetVarRef(drop_cv));
                    rb.emit(Instruction::Call(0));
                    rb.emit(Instruction::Drop);
                    rb.emit(Instruction::GetArg(0));
                    rb.emit(Instruction::Return);

                    rb.bind_label(has_match)?;
                    // Notify O(1) dirty row & set `ArrayElements` dirty mask in Domain 0!
                    let notify_cv = rb.capture_parent_local(
                        dirty_slots.notify_dirty_row_local,
                        "__pui_notify_dirty_row",
                        false,
                        false,
                    )?;
                    let regs_cv =
                        rb.capture_parent_local(regs_loc, "__pui_arr_regs", false, false)?;
                    rb.emit(Instruction::GetVarRef(notify_cv));
                    rb.emit(Instruction::GetVarRef(regs_cv));
                    rb.emit(Instruction::GetLocal(matched_loc));
                    rb.emit(Instruction::Call(2));
                    rb.emit(Instruction::Drop);

                    let epath = ModelPath::ArrayElements(arr_chain.clone());
                    let d0_mask = dirty
                        .domains
                        .first()
                        .map(|d| d.write_mask_for([&epath]))
                        .unwrap_or_default();
                    for (w_i, &bits) in d0_mask.words.iter().enumerate() {
                        if bits != 0
                            && let Some(&w_loc) =
                                dirty_slots.domain_words.first().and_then(|v| v.get(w_i))
                        {
                            let wname = format!("__pui_d0_w{w_i}");
                            let wcv = rb.capture_parent_local(w_loc, &wname, false, false)?;
                            rb.emit(Instruction::GetVarRef(wcv));
                            rb.push_i32(bits as i32);
                            rb.emit(Instruction::BitOr);
                            rb.emit(Instruction::PutVarRef(wcv));
                        }
                    }

                    let tx_cv = rb.capture_parent_local(
                        txm.compiled_fn_local,
                        &txm.compiled_fn_name,
                        false,
                        false,
                    )?;
                    rb.emit_reuse_array_with(
                        |b2| {
                            b2.emit(Instruction::GetArg(0));
                            Ok(())
                        },
                        |b2| {
                            b2.emit(Instruction::GetLocal(matched_loc));
                            Ok(())
                        },
                        |b2| {
                            b2.emit(Instruction::GetVarRef(tx_cv));
                            b2.emit(Instruction::GetArg(0));
                            b2.emit(Instruction::GetLocal(matched_loc));
                            b2.emit(Instruction::GetArrayEl);
                            for i in 0..total_extra {
                                b2.emit(Instruction::GetArg((2 + i) as u16));
                            }
                            b2.emit(Instruction::Call((1 + total_extra) as u16));
                            Ok(())
                        },
                    )?;
                    rb.emit(Instruction::Return);
                    let rk_uf = rb.finish("__pui_tx.ts", schemas.clone())?;
                    let (rk_reg_name, rk_reg_loc) =
                        cache.register_fn(rk_name, rk_uf, entry_mod, entry_span, true)?;

                    let mut hints_with_rk = vec![if *is_string_key {
                        TsTypeHint::Primitive
                    } else {
                        TsTypeHint::Number
                    }];
                    hints_with_rk.extend(extra_hints);
                    let (wn, wl) = cache.wrap_updater_along_struct_chain(
                        &root_ty,
                        arr_chain,
                        &rk_reg_name,
                        rk_reg_loc,
                        &hints_with_rk,
                        entry_mod,
                        entry_span,
                    )?;
                    lens_tx_wrappers.insert((txm.tx_idx, lens.lens_id), (wn, wl));
                }
                LensKind::ArrayRowByIndex { arr_chain } => {
                    let arr_ty = layout
                        .resolve_field_chain(&root_ty, arr_chain)
                        .unwrap_or_else(|| ModelType::Array(Box::new(lens.slice_type.clone())));
                    let arr_hint = layout.ts_hint_for(&arr_ty);
                    let uid = cache.next_uid;
                    cache.next_uid += 1;
                    let ri_name = format!("__pui_rowidx_{uid}_tx{}", txm.tx_id);
                    let mut rb = StackFnBuilder::new(Some(&ri_name));
                    rb.add_param("arr", arr_hint)?;
                    rb.add_param("idx", TsTypeHint::Number)?;
                    for i in 0..total_extra {
                        rb.add_param(&format!("a{i}"), TsTypeHint::Unknown)?;
                    }
                    rb.set_return_hint(arr_hint);
                    let oob = rb.new_label();
                    rb.emit(Instruction::GetArg(1));
                    rb.push_i32(0);
                    rb.emit(Instruction::Lt);
                    rb.emit_jump(JumpOp::IfTrue, oob);
                    rb.emit(Instruction::GetArg(1));
                    rb.emit(Instruction::GetArg(0));
                    rb.get_field("length")?;
                    rb.emit(Instruction::Gte);
                    rb.emit_jump(JumpOp::IfTrue, oob);

                    let epath = ModelPath::ArrayElements(arr_chain.clone());
                    let d0_mask = dirty
                        .domains
                        .first()
                        .map(|d| d.write_mask_for([&epath]))
                        .unwrap_or_default();
                    for (w_i, &bits) in d0_mask.words.iter().enumerate() {
                        if bits != 0
                            && let Some(&w_loc) =
                                dirty_slots.domain_words.first().and_then(|v| v.get(w_i))
                        {
                            let wname = format!("__pui_d0_w{w_i}");
                            let wcv = rb.capture_parent_local(w_loc, &wname, false, false)?;
                            rb.emit(Instruction::GetVarRef(wcv));
                            rb.push_i32(bits as i32);
                            rb.emit(Instruction::BitOr);
                            rb.emit(Instruction::PutVarRef(wcv));
                        }
                    }

                    let tx_cv = rb.capture_parent_local(
                        txm.compiled_fn_local,
                        &txm.compiled_fn_name,
                        false,
                        false,
                    )?;
                    rb.emit_reuse_array_with(
                        |b2| {
                            b2.emit(Instruction::GetArg(0));
                            Ok(())
                        },
                        |b2| {
                            b2.emit(Instruction::GetArg(1));
                            Ok(())
                        },
                        |b2| {
                            b2.emit(Instruction::GetVarRef(tx_cv));
                            b2.emit(Instruction::GetArg(0));
                            b2.emit(Instruction::GetArg(1));
                            b2.emit(Instruction::GetArrayEl);
                            for i in 0..total_extra {
                                b2.emit(Instruction::GetArg((2 + i) as u16));
                            }
                            b2.emit(Instruction::Call((1 + total_extra) as u16));
                            Ok(())
                        },
                    )?;
                    rb.emit(Instruction::Return);
                    rb.bind_label(oob)?;
                    rb.emit(Instruction::GetArg(0));
                    rb.emit(Instruction::Return);
                    let ri_uf = rb.finish("__pui_tx.ts", schemas.clone())?;
                    let (ri_reg_name, ri_reg_loc) =
                        cache.register_fn(ri_name, ri_uf, entry_mod, entry_span, true)?;

                    let mut hints_with_idx = vec![TsTypeHint::Number];
                    hints_with_idx.extend(extra_hints);
                    let (wn, wl) = cache.wrap_updater_along_struct_chain(
                        &root_ty,
                        arr_chain,
                        &ri_reg_name,
                        ri_reg_loc,
                        &hints_with_idx,
                        entry_mod,
                        entry_span,
                    )?;
                    lens_tx_wrappers.insert((txm.tx_idx, lens.lens_id), (wn, wl));
                }
                LensKind::NestedArrayPath {
                    levels,
                    tail_fields,
                } => {
                    // Resolve types at every nesting level from `root_ty` downward
                    let mut parent_tys: Vec<ModelType> = Vec::with_capacity(levels.len());
                    let mut arr_tys: Vec<ModelType> = Vec::with_capacity(levels.len());
                    let mut elem_tys: Vec<ModelType> = Vec::with_capacity(levels.len());
                    let mut cur_ty = root_ty.clone();
                    for lvl in levels {
                        parent_tys.push(cur_ty.clone());
                        let arr_ty = layout
                            .resolve_field_chain(&cur_ty, &lvl.arr_chain)
                            .unwrap_or_else(|| {
                                ModelType::Array(Box::new(ModelType::PermissivePlain))
                            });
                        let elem_ty = match &arr_ty {
                            ModelType::Array(inner) => (**inner).clone(),
                            _ => ModelType::PermissivePlain,
                        };
                        arr_tys.push(arr_ty);
                        elem_tys.push(elem_ty.clone());
                        cur_ty = elem_ty;
                    }

                    let mut cur_name = txm.compiled_fn_name.clone();
                    let mut cur_loc = txm.compiled_fn_local;
                    let mut cur_hints: Vec<TsTypeHint> = extra_hints.clone();

                    if !tail_fields.is_empty() {
                        let inner_elem_ty = elem_tys
                            .last()
                            .cloned()
                            .unwrap_or_else(|| lens.slice_type.clone());
                        let (wn, wl) = cache.wrap_updater_along_struct_chain(
                            &inner_elem_ty,
                            tail_fields,
                            &cur_name,
                            cur_loc,
                            &cur_hints,
                            entry_mod,
                            entry_span,
                        )?;
                        cur_name = wn;
                        cur_loc = wl;
                    }

                    for lvl_idx in (0..levels.len()).rev() {
                        let lvl = &levels[lvl_idx];
                        let arr_ty = &arr_tys[lvl_idx];
                        let parent_ty = &parent_tys[lvl_idx];
                        let arr_hint = layout.ts_hint_for(arr_ty);
                        let inner_extra = cur_hints.len();
                        let uid = cache.next_uid;
                        cache.next_uid += 1;
                        let step_name = format!("__pui_nrow_{uid}_l{lvl_idx}_tx{}", txm.tx_id);
                        let mut rb = StackFnBuilder::new(Some(&step_name));
                        rb.add_param("arr", arr_hint)?;
                        let key_hint = match &lvl.key {
                            Some((_, true)) => TsTypeHint::Primitive,
                            _ => TsTypeHint::Number,
                        };
                        rb.add_param("k", key_hint)?;
                        for (ei, &eh) in cur_hints.iter().enumerate() {
                            rb.add_param(&format!("a{ei}"), eh)?;
                        }
                        rb.set_return_hint(arr_hint);

                        let matched_loc =
                            rb.alloc_local(Some("mIdx"), false, false, TsTypeHint::Number)?;
                        let has_match = rb.new_label();

                        if let Some((key_field, _)) = &lvl.key {
                            let i_loc =
                                rb.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
                            let n_loc =
                                rb.alloc_local(Some("n"), false, false, TsTypeHint::Number)?;
                            rb.push_i32(-1);
                            rb.emit(Instruction::PutLocal(matched_loc));
                            rb.push_i32(0);
                            rb.emit(Instruction::PutLocal(i_loc));
                            rb.emit(Instruction::GetArg(0));
                            rb.get_field("length")?;
                            rb.emit(Instruction::PutLocal(n_loc));

                            let top = rb.new_label();
                            let found_lbl = rb.new_label();
                            let done_scan = rb.new_label();
                            rb.bind_label(top)?;
                            rb.emit(Instruction::GetLocal(i_loc));
                            rb.emit(Instruction::GetLocal(n_loc));
                            rb.emit(Instruction::Lt);
                            rb.emit_jump(JumpOp::IfFalse, done_scan);

                            rb.emit(Instruction::GetArg(0));
                            rb.emit(Instruction::GetLocal(i_loc));
                            rb.emit(Instruction::GetArrayEl);
                            rb.get_field(key_field)?;
                            rb.emit(Instruction::GetArg(1));
                            rb.emit(Instruction::StrictEq);
                            rb.emit_jump(JumpOp::IfTrue, found_lbl);

                            rb.emit(Instruction::GetLocal(i_loc));
                            rb.push_i32(1);
                            rb.emit(Instruction::Add);
                            rb.emit(Instruction::PutLocal(i_loc));
                            rb.emit_jump(JumpOp::Goto, top);

                            rb.bind_label(found_lbl)?;
                            rb.emit(Instruction::GetLocal(i_loc));
                            rb.emit(Instruction::PutLocal(matched_loc));

                            rb.bind_label(done_scan)?;
                            rb.emit(Instruction::GetLocal(matched_loc));
                            rb.push_i32(0);
                            rb.emit(Instruction::Gte);
                            rb.emit_jump(JumpOp::IfTrue, has_match);

                            let drop_cv = rb.capture_parent_local(
                                record_dropped_loc,
                                "__pui_recordDroppedRowMessage",
                                false,
                                false,
                            )?;
                            rb.emit(Instruction::GetVarRef(drop_cv));
                            rb.emit(Instruction::Call(0));
                            rb.emit(Instruction::Drop);
                            rb.emit(Instruction::GetArg(0));
                            rb.emit(Instruction::Return);
                        } else {
                            let oob = rb.new_label();
                            rb.emit(Instruction::GetArg(1));
                            rb.emit(Instruction::PutLocal(matched_loc));
                            rb.emit(Instruction::GetLocal(matched_loc));
                            rb.push_i32(0);
                            rb.emit(Instruction::Lt);
                            rb.emit_jump(JumpOp::IfTrue, oob);
                            rb.emit(Instruction::GetLocal(matched_loc));
                            rb.emit(Instruction::GetArg(0));
                            rb.get_field("length")?;
                            rb.emit(Instruction::Gte);
                            rb.emit_jump(JumpOp::IfFalse, has_match);
                            rb.bind_label(oob)?;
                            rb.emit(Instruction::GetArg(0));
                            rb.emit(Instruction::Return);
                        }

                        rb.bind_label(has_match)?;
                        if lvl_idx == 0 {
                            if lvl.key.is_some() {
                                let (_, regs_loc) = dirty_slots
                                    .ensure_array_path_regions(&lvl.arr_chain, cache.linker)?;
                                let notify_cv = rb.capture_parent_local(
                                    dirty_slots.notify_dirty_row_local,
                                    "__pui_notify_dirty_row",
                                    false,
                                    false,
                                )?;
                                let regs_cv = rb.capture_parent_local(
                                    regs_loc,
                                    "__pui_arr_regs",
                                    false,
                                    false,
                                )?;
                                rb.emit(Instruction::GetVarRef(notify_cv));
                                rb.emit(Instruction::GetVarRef(regs_cv));
                                rb.emit(Instruction::GetLocal(matched_loc));
                                rb.emit(Instruction::Call(2));
                                rb.emit(Instruction::Drop);
                            }
                            let epath = ModelPath::ArrayElements(lvl.arr_chain.clone());
                            let d0_mask = dirty
                                .domains
                                .first()
                                .map(|d| d.write_mask_for([&epath]))
                                .unwrap_or_default();
                            for (w_i, &bits) in d0_mask.words.iter().enumerate() {
                                if bits != 0
                                    && let Some(&w_loc) =
                                        dirty_slots.domain_words.first().and_then(|v| v.get(w_i))
                                {
                                    let wname = format!("__pui_d0_w{w_i}");
                                    let wcv =
                                        rb.capture_parent_local(w_loc, &wname, false, false)?;
                                    rb.emit(Instruction::GetVarRef(wcv));
                                    rb.push_i32(bits as i32);
                                    rb.emit(Instruction::BitOr);
                                    rb.emit(Instruction::PutVarRef(wcv));
                                }
                            }
                        }

                        let inner_cv = rb.capture_parent_local(cur_loc, &cur_name, false, false)?;
                        rb.emit_reuse_array_with(
                            |b2| {
                                b2.emit(Instruction::GetArg(0));
                                Ok(())
                            },
                            |b2| {
                                b2.emit(Instruction::GetLocal(matched_loc));
                                Ok(())
                            },
                            |b2| {
                                b2.emit(Instruction::GetVarRef(inner_cv));
                                b2.emit(Instruction::GetArg(0));
                                b2.emit(Instruction::GetLocal(matched_loc));
                                b2.emit(Instruction::GetArrayEl);
                                for ei in 0..inner_extra {
                                    b2.emit(Instruction::GetArg((2 + ei) as u16));
                                }
                                b2.emit(Instruction::Call((1 + inner_extra) as u16));
                                Ok(())
                            },
                        )?;
                        rb.emit(Instruction::Return);
                        let step_uf = rb.finish("__pui_tx.ts", schemas.clone())?;
                        let (step_reg_name, step_reg_loc) =
                            cache.register_fn(step_name, step_uf, entry_mod, entry_span, true)?;

                        let mut next_hints = Vec::with_capacity(1 + cur_hints.len());
                        next_hints.push(key_hint);
                        next_hints.extend(cur_hints);
                        let (wn, wl) = cache.wrap_updater_along_struct_chain(
                            parent_ty,
                            &lvl.arr_chain,
                            &step_reg_name,
                            step_reg_loc,
                            &next_hints,
                            entry_mod,
                            entry_span,
                        )?;
                        cur_name = wn;
                        cur_loc = wl;
                        cur_hints = next_hints;
                    }
                    lens_tx_wrappers.insert((txm.tx_idx, lens.lens_id), (cur_name, cur_loc));
                }
            }
        }
    }

    fn_inits.extend(cache.fn_inits);
    obligations.extend(cache.obligations);

    // ---- Build `__pui_step_one(model, slot)` (`TreeUniqueInOut`) ----
    let step_one_loc =
        linker
            .bundle
            .alloc_local(Some("__pui_step_one"), false, false, TsTypeHint::Unknown)?;
    let mut sb = StackFnBuilder::new(Some("__pui_step_one"));
    sb.add_param("m", root_hint)?;
    sb.add_param("slot", TsTypeHint::Number)?;
    sb.set_return_hint(root_hint);

    let has_non_root_lenses = lenses.lenses.iter().any(|l| l.lens_id != 0);
    let any_nested_lens_keys = lenses
        .lenses
        .iter()
        .any(|l| matches!(&l.kind, LensKind::NestedArrayPath { levels, .. } if levels.len() > 1));
    let any_tx_has_args = any_nested_lens_keys
        || tx_out
            .txs
            .iter()
            .any(|t| prog.reachable_txs.contains(&t.tx_idx) && !t.user_arg_shapes.is_empty());
    let any_tx_has_non_scalar_args = tx_out.txs.iter().any(|t| {
        prog.reachable_txs.contains(&t.tx_idx)
            && !t.user_arg_shapes.is_empty()
            && !t
                .user_arg_shapes
                .iter()
                .all(|s| matches!(s, Some(FlatArgShape::Scalar(_))))
    });

    let tx_id_loc = sb.alloc_local(Some("txId"), false, false, TsTypeHint::Number)?;
    let lens_id_loc = sb.alloc_local(Some("lensId"), false, false, TsTypeHint::Number)?;
    let arg_s_loc = sb.alloc_local(Some("argStart"), false, false, TsTypeHint::Number)?;
    let arg_c_loc = sb.alloc_local(Some("argCount"), false, false, TsTypeHint::Number)?;

    let stx_cv = sb.capture_parent_local(slot_tx_loc, "__pui_slotTxId", false, false)?;
    sb.emit(Instruction::GetVarRef(stx_cv));
    sb.emit(Instruction::GetArg(1));
    sb.emit(Instruction::Call(1));
    sb.emit(Instruction::PutLocal(tx_id_loc));

    if has_non_root_lenses {
        let sln_cv = sb.capture_parent_local(slot_lens_loc, "__pui_slotLensId", false, false)?;
        sb.emit(Instruction::GetVarRef(sln_cv));
        sb.emit(Instruction::GetArg(1));
        sb.emit(Instruction::Call(1));
        sb.emit(Instruction::PutLocal(lens_id_loc));
    }

    if any_tx_has_args {
        let sas_cv = sb.capture_parent_local(slot_as_loc, "__pui_slotArgStart", false, false)?;
        sb.emit(Instruction::GetVarRef(sas_cv));
        sb.emit(Instruction::GetArg(1));
        sb.emit(Instruction::Call(1));
        sb.emit(Instruction::PutLocal(arg_s_loc));
    }

    if any_tx_has_non_scalar_args {
        let sac_cv = sb.capture_parent_local(slot_ac_loc, "__pui_slotArgCount", false, false)?;
        sb.emit(Instruction::GetVarRef(sac_cv));
        sb.emit(Instruction::GetArg(1));
        sb.emit(Instruction::Call(1));
        sb.emit(Instruction::PutLocal(arg_c_loc));
    }

    for txm in &tx_out.txs {
        if !prog.reachable_txs.contains(&txm.tx_idx) {
            continue;
        }
        let next_tx_lbl = sb.new_label();
        sb.emit(Instruction::GetLocal(tx_id_loc));
        sb.push_i32(i32::from(txm.tx_id));
        sb.emit(Instruction::StrictEq);
        sb.emit_jump(JumpOp::IfFalse, next_tx_lbl);

        // Materialize user payload args into temp locals BEFORE pushing `GetArg(0)`!
        let user_argc = txm.user_arg_shapes.len();
        let all_scalar = txm
            .user_arg_shapes
            .iter()
            .all(|s| matches!(s, Some(FlatArgShape::Scalar(_))));
        let mut user_arg_locs = Vec::with_capacity(user_argc);
        if user_argc > 0 {
            if all_scalar {
                for (ai, sh_opt) in txm.user_arg_shapes.iter().enumerate() {
                    let al = sb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                    let Some(FlatArgShape::Scalar(sk)) = sh_opt else {
                        unreachable!();
                    };
                    let (rname, rloc) = match sk {
                        FlatScalarKind::Number => ("__pui_readArgNum", read_num_loc),
                        FlatScalarKind::Boolean => ("__pui_readArgBool", read_bool_loc),
                        FlatScalarKind::String => ("__pui_readArgStr", read_str_loc),
                    };
                    let rcv = sb.capture_parent_local(rloc, rname, false, false)?;
                    sb.emit(Instruction::GetVarRef(rcv));
                    sb.emit(Instruction::GetLocal(arg_s_loc));
                    if ai > 0 {
                        sb.push_i32(ai as i32);
                        sb.emit(Instruction::Add);
                    }
                    sb.emit(Instruction::Call(1));
                    sb.emit(Instruction::PutLocal(al));
                    user_arg_locs.push(al);
                }
            } else {
                // Unflatten flat-record / `Result<T, E>` args (`__pui_unflattenMessageArgs(argStart, argCount)`)
                let arr_l = sb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                let ucv = sb.capture_parent_local(
                    unflatten_loc,
                    "__pui_unflattenMessageArgs",
                    false,
                    false,
                )?;
                sb.emit(Instruction::GetVarRef(ucv));
                sb.emit(Instruction::GetLocal(arg_s_loc));
                sb.emit(Instruction::GetLocal(arg_c_loc));
                sb.emit(Instruction::Call(2));
                sb.emit(Instruction::PutLocal(arr_l));
                for ai in 0..user_argc {
                    let al = sb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                    sb.emit(Instruction::GetLocal(arr_l));
                    sb.push_i32(ai as i32);
                    sb.emit(Instruction::GetArrayEl);
                    sb.emit(Instruction::PutLocal(al));
                    user_arg_locs.push(al);
                }
            }
        }

        // Dispatch by `lensId`
        // 1. Check non-root lenses matching `txm.tx_idx`
        for lens in &lenses.lenses {
            if lens.lens_id == 0 {
                continue;
            }
            let Some((wname, wloc)) = lens_tx_wrappers.get(&(txm.tx_idx, lens.lens_id)) else {
                continue;
            };
            let next_lens_lbl = sb.new_label();
            sb.emit(Instruction::GetLocal(lens_id_loc));
            sb.push_i32(i32::from(lens.lens_id));
            sb.emit(Instruction::StrictEq);
            sb.emit_jump(JumpOp::IfFalse, next_lens_lbl);

            let mut extra_key_locs: Vec<u16> = Vec::new();
            let rk_tmp = match &lens.kind {
                LensKind::ArrayRowByKey { is_string_key, .. } => {
                    let t = sb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                    if *is_string_key {
                        let cv = sb.capture_parent_local(
                            slot_rks_loc,
                            "__pui_slotRowKeyStr",
                            false,
                            false,
                        )?;
                        sb.emit(Instruction::GetVarRef(cv));
                    } else {
                        let cv = sb.capture_parent_local(
                            slot_rkn_loc,
                            "__pui_slotRowKeyNum",
                            false,
                            false,
                        )?;
                        sb.emit(Instruction::GetVarRef(cv));
                    }
                    sb.emit(Instruction::GetArg(1));
                    sb.emit(Instruction::Call(1));
                    sb.emit(Instruction::PutLocal(t));
                    Some(t)
                }
                LensKind::ArrayRowByIndex { .. } => {
                    let t = sb.alloc_local(None, false, false, TsTypeHint::Number)?;
                    let cv =
                        sb.capture_parent_local(slot_rkn_loc, "__pui_slotRowKeyNum", false, false)?;
                    sb.emit(Instruction::GetVarRef(cv));
                    sb.emit(Instruction::GetArg(1));
                    sb.emit(Instruction::Call(1));
                    sb.emit(Instruction::PutLocal(t));
                    Some(t)
                }
                LensKind::NestedArrayPath { levels, .. } => {
                    // Outer keys `0..levels.len()-1` live after `user_argc` in flat arg ring!
                    for (k_i, lvl) in levels[..levels.len().saturating_sub(1)].iter().enumerate() {
                        let is_str = matches!(lvl.key, Some((_, true)));
                        let kl = sb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                        let (rname, rloc) = if is_str {
                            ("__pui_readArgStr", read_str_loc)
                        } else {
                            ("__pui_readArgNum", read_num_loc)
                        };
                        let rcv = sb.capture_parent_local(rloc, rname, false, false)?;
                        sb.emit(Instruction::GetVarRef(rcv));
                        sb.emit(Instruction::GetLocal(arg_s_loc));
                        let off = user_argc + k_i;
                        if off > 0 {
                            sb.push_i32(off as i32);
                            sb.emit(Instruction::Add);
                        }
                        sb.emit(Instruction::Call(1));
                        sb.emit(Instruction::PutLocal(kl));
                        extra_key_locs.push(kl);
                    }
                    // Innermost key lives in `slotRowKeyStr` / `slotRowKeyNum`!
                    let inner_is_str = levels
                        .last()
                        .is_some_and(|l| matches!(l.key, Some((_, true))));
                    let t = sb.alloc_local(None, false, false, TsTypeHint::Unknown)?;
                    let cv = if inner_is_str {
                        sb.capture_parent_local(slot_rks_loc, "__pui_slotRowKeyStr", false, false)?
                    } else {
                        sb.capture_parent_local(slot_rkn_loc, "__pui_slotRowKeyNum", false, false)?
                    };
                    sb.emit(Instruction::GetVarRef(cv));
                    sb.emit(Instruction::GetArg(1));
                    sb.emit(Instruction::Call(1));
                    sb.emit(Instruction::PutLocal(t));
                    Some(t)
                }
                LensKind::StructPath(chain) => {
                    // Set Domain 0 dirty bits for `ModelPath::Field(chain)` when dispatching a
                    // struct-slice transaction (`tx(m.sub, ...)`) whose internal summary writes
                    // were relative to `Sub` rather than root `Model`!
                    let spath = ModelPath::Field(chain.clone());
                    let d0_mask = dirty
                        .domains
                        .first()
                        .map(|d| d.write_mask_for([&spath]))
                        .unwrap_or_default();
                    for (w_i, &bits) in d0_mask.words.iter().enumerate() {
                        if bits != 0
                            && let Some(&w_loc) =
                                dirty_slots.domain_words.first().and_then(|v| v.get(w_i))
                        {
                            let wname = format!("__pui_d0_w{w_i}");
                            let wcv = sb.capture_parent_local(w_loc, &wname, false, false)?;
                            sb.emit(Instruction::GetVarRef(wcv));
                            sb.push_i32(bits as i32);
                            sb.emit(Instruction::BitOr);
                            sb.emit(Instruction::PutVarRef(wcv));
                        }
                    }
                    None
                }
                LensKind::Root => None,
            };

            let wcv = sb.capture_parent_local(*wloc, wname, false, false)?;
            sb.emit(Instruction::GetVarRef(wcv));
            sb.emit(Instruction::GetArg(0));
            let mut argc = 1u16;
            for &ekl in &extra_key_locs {
                sb.emit(Instruction::GetLocal(ekl));
                argc += 1;
            }
            if let Some(rkt) = rk_tmp {
                sb.emit(Instruction::GetLocal(rkt));
                argc += 1;
            }
            for &ual in &user_arg_locs {
                sb.emit(Instruction::GetLocal(ual));
                argc += 1;
            }
            if txm.has_fx_param {
                let fx_cv = sb.capture_parent_local(fx_outlet_loc, "kernelFxOutlet", true, true)?;
                sb.emit(Instruction::GetVarRef(fx_cv));
                argc += 1;
            }
            sb.emit(Instruction::Call(argc));
            sb.emit(Instruction::Return);

            sb.bind_label(next_lens_lbl)?;
        }

        // 2. Root lens (`lensId == 0`) when `txm.slice_type == root_ty`
        if txm.slice_type == root_ty {
            let txcv = sb.capture_parent_local(
                txm.compiled_fn_local,
                &txm.compiled_fn_name,
                false,
                false,
            )?;
            sb.emit(Instruction::GetVarRef(txcv));
            sb.emit(Instruction::GetArg(0));
            let mut argc = 1u16;
            for &ual in &user_arg_locs {
                sb.emit(Instruction::GetLocal(ual));
                argc += 1;
            }
            if txm.has_fx_param {
                let fx_cv = sb.capture_parent_local(fx_outlet_loc, "kernelFxOutlet", true, true)?;
                sb.emit(Instruction::GetVarRef(fx_cv));
                argc += 1;
            }
            sb.emit(Instruction::Call(argc));
            sb.emit(Instruction::Return);
        }

        sb.bind_label(next_tx_lbl)?;
    }

    sb.emit(Instruction::GetArg(0));
    sb.emit(Instruction::Return);
    let step_one_uf = sb.finish("__pui_tx.ts", schemas.clone())?;
    let step_one_c = linker.bundle.add_child(step_one_uf)?;
    fn_inits.push((step_one_loc, step_one_c));
    if root_ty.is_linear_heap() {
        obligations.push(("__pui_step_one".to_owned(), entry_mod, entry_span, true));
    }

    // ---- Build `__pui_app_step(model)` (`TreeUniqueInOut` — ZERO `try/catch`!) ----
    let app_step_loc =
        linker
            .bundle
            .alloc_local(Some("__pui_app_step"), false, false, TsTypeHint::Unknown)?;
    let mut ab = StackFnBuilder::new(Some("__pui_app_step"));
    ab.add_param("m", root_hint)?;
    ab.add_param("limit", TsTypeHint::Unknown)?;
    ab.set_return_hint(root_hint);

    let to_drain_loc = ab.alloc_local(Some("toDrain"), false, false, TsTypeHint::Number)?;
    let idx_loc = ab.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
    let slot_loc = ab.alloc_local(Some("slot"), false, false, TsTypeHint::Number)?;

    let has_ports_or_fx = !prog.ports.is_empty() || tx_out.txs.iter().any(|t| t.has_fx_param);
    let fast_root0_txs: Vec<_> = if !has_ports_or_fx {
        tx_out
            .txs
            .iter()
            .filter(|t| {
                prog.reachable_txs.contains(&t.tx_idx)
                    && t.slice_type == root_ty
                    && t.user_arg_shapes.is_empty()
                    && !t.has_fx_param
            })
            .collect()
    } else {
        Vec::new()
    };

    if !fast_root0_txs.is_empty() {
        let fast_tx_loc = ab.alloc_local(None, false, false, TsTypeHint::Number)?;
        let pfr_cv =
            ab.capture_parent_local(pop_fast_root0_loc, "__pui_popFastRoot0", false, false)?;
        let cost_cv = ab.capture_parent_local(cost_loc, "__pui_COST", false, false)?;
        let slow_drain_lbl = ab.new_label();

        ab.emit(Instruction::GetVarRef(pfr_cv));
        ab.emit(Instruction::Call(0));
        ab.emit(Instruction::SetLocal(fast_tx_loc));
        ab.push_i32(0);
        ab.emit(Instruction::Gte);
        ab.emit_jump(JumpOp::IfFalse, slow_drain_lbl);

        // `__pui_COST[0] = __pui_COST[0] + 1`
        ab.emit(Instruction::GetVarRef(cost_cv));
        ab.push_i32(0);
        ab.emit(Instruction::GetVarRef(cost_cv));
        ab.push_i32(0);
        ab.emit(Instruction::GetArrayEl);
        ab.push_i32(1);
        ab.emit(Instruction::Add);
        ab.emit(Instruction::PutArrayEl);

        for txm in &fast_root0_txs {
            let next_fast_lbl = ab.new_label();
            ab.emit(Instruction::GetLocal(fast_tx_loc));
            ab.push_i32(i32::from(txm.tx_id));
            ab.emit(Instruction::StrictEq);
            ab.emit_jump(JumpOp::IfFalse, next_fast_lbl);
            let txcv = ab.capture_parent_local(
                txm.compiled_fn_local,
                &txm.compiled_fn_name,
                false,
                false,
            )?;
            ab.emit(Instruction::GetVarRef(txcv));
            ab.emit(Instruction::GetArg(0));
            ab.emit(Instruction::Call(1));
            ab.emit(Instruction::Return);
            ab.bind_label(next_fast_lbl)?;
        }
        ab.emit(Instruction::GetArg(0));
        ab.emit(Instruction::Return);
        ab.bind_label(slow_drain_lbl)?;
    }

    let qs_cv = ab.capture_parent_local(queue_size_loc, "__pui_queueSize", false, false)?;
    let rm_cv = ab.capture_parent_local(record_msgs_loc, "__pui_recordMessages", false, false)?;
    let ps_cv = ab.capture_parent_local(pop_slot_loc, "__pui_popMessageSlot", false, false)?;
    let fb_fc_cvs = if has_ports_or_fx {
        let fb = ab.capture_parent_local(fx_begin_loc, "__pui_fxBeginTx", false, false)?;
        let fc = ab.capture_parent_local(fx_commit_loc, "__pui_fxCommitTx", false, false)?;
        Some((fb, fc))
    } else {
        None
    };
    let cq_cv =
        ab.capture_parent_local(compact_q_loc, "__pui_compactQueueIfEmpty", false, false)?;
    let so_cv = ab.capture_parent_local(step_one_loc, "__pui_step_one", false, false)?;

    let has_work_lbl = ab.new_label();
    ab.emit(Instruction::GetVarRef(qs_cv));
    ab.emit(Instruction::Call(0));
    ab.emit(Instruction::SetLocal(to_drain_loc));
    ab.push_i32(0);
    ab.emit(Instruction::Gt);
    ab.emit_jump(JumpOp::IfTrue, has_work_lbl);
    ab.emit(Instruction::GetArg(0));
    ab.emit(Instruction::Return);

    ab.bind_label(has_work_lbl)?;
    let no_limit_lbl = ab.new_label();
    ab.emit(Instruction::GetArg(1));
    ab.push_i32(1);
    ab.emit(Instruction::StrictEq);
    ab.emit_jump(JumpOp::IfFalse, no_limit_lbl);
    ab.push_i32(1);
    ab.emit(Instruction::PutLocal(to_drain_loc));
    ab.bind_label(no_limit_lbl)?;

    ab.emit(Instruction::GetVarRef(rm_cv));
    ab.emit(Instruction::GetLocal(to_drain_loc));
    ab.emit(Instruction::Call(1));
    ab.emit(Instruction::Drop);

    ab.push_i32(0);
    ab.emit(Instruction::PutLocal(idx_loc));

    let loop_top = ab.new_label();
    let loop_done = ab.new_label();
    ab.bind_label(loop_top)?;
    ab.emit(Instruction::GetLocal(idx_loc));
    ab.emit(Instruction::GetLocal(to_drain_loc));
    ab.emit(Instruction::Lt);
    ab.emit_jump(JumpOp::IfFalse, loop_done);

    ab.emit(Instruction::GetVarRef(ps_cv));
    ab.emit(Instruction::Call(0));
    ab.emit(Instruction::SetLocal(slot_loc));
    ab.push_i32(0);
    ab.emit(Instruction::Lt);
    ab.emit_jump(JumpOp::IfTrue, loop_done);

    if let Some((fb_cv, _)) = fb_fc_cvs {
        ab.emit(Instruction::GetVarRef(fb_cv));
        ab.emit(Instruction::Call(0));
        ab.emit(Instruction::Drop);
    }

    // Direct `CallLinear` on `Arg(0)` -> `PutArg(0)`!
    ab.emit(Instruction::GetVarRef(so_cv));
    ab.emit(Instruction::GetArg(0));
    ab.emit(Instruction::GetLocal(slot_loc));
    ab.emit(Instruction::Call(2));
    ab.emit(Instruction::PutArg(0));

    if let Some((_, fc_cv)) = fb_fc_cvs {
        ab.emit(Instruction::GetVarRef(fc_cv));
        ab.emit(Instruction::Call(0));
        ab.emit(Instruction::Drop);
    }

    ab.emit(Instruction::GetLocal(idx_loc));
    ab.push_i32(1);
    ab.emit(Instruction::Add);
    ab.emit(Instruction::PutLocal(idx_loc));
    ab.emit_jump(JumpOp::Goto, loop_top);

    ab.bind_label(loop_done)?;
    ab.emit(Instruction::GetVarRef(cq_cv));
    ab.emit(Instruction::Call(0));
    ab.emit(Instruction::Drop);

    ab.emit(Instruction::GetArg(0));
    ab.emit(Instruction::Return);

    let app_step_uf = ab.finish("__pui_tx.ts", schemas)?;
    let app_step_c = linker.bundle.add_child(app_step_uf)?;
    fn_inits.push((app_step_loc, app_step_c));
    if root_ty.is_linear_heap() {
        obligations.push(("__pui_app_step".to_owned(), entry_mod, entry_span, true));
    }

    Ok((app_step_loc, fn_inits, obligations))
}
