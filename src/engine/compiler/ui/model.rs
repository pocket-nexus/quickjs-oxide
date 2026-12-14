//! Single-frontend `Model` layout analysis (`UiModuleMeta`), `Shared<T>` & `Json`
//! shared islands (`D18`), `PUI101`–`PUI107` / `PUI220`–`PUI221` type checks (`D17`),
//! unified cross-module `TsStructSchema` emission, `C5` literal key reordering, and
//! pure-borrowing `StackFnBuilder` schema codecs
//! (`docs/perceus-ui/programming-model.md#3-the-model`,
//! `docs/perceus-ui/implementation.md#24-model-layout`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::UnlinkedFunction;
use crate::engine::code::function::metadata::{TsFieldType, TsStructSchema, TsTypeHint};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::ir::function::FunctionIr;
use crate::engine::compiler::model::ir::{IrOp, SpannedIrOp};
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiFixEdit};
use crate::engine::compiler::ui::emitter::{
    ForwardIrBuilder, JumpOp, ModuleIrLinker, StackFnBuilder, clone_spanned_ir_op,
    instruction_jump_target_mut,
};
use crate::engine::compiler::ui::front_end::{UiObjectMember, UiTypeExpr, UiTypeParam};
use crate::engine::compiler::ui::module_graph::{
    LinkedProgram, ModuleId, ModuleRole, ResolvedSymbol, ResolvedTypeRef, ir_const_string,
};

pub type ModelStructId = usize;
pub type DomainId = usize;

/// Canonical resolved model type in Perceus-UI (`Implementation §2.4`, `D18`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ModelType {
    Number,
    Boolean,
    String,
    /// Union of string literals (`"all" | "active" | "done"`).
    StringEnum(Vec<String>),
    /// Packed struct (`interface` or concrete object type in linear tree).
    Struct(ModelStructId),
    /// Linear array `T[]`.
    Array(Box<ModelType>),
    /// Discriminated union of variant structs with a literal tag field (`page`, `status`, `kind`, `ok`, ...).
    DiscriminatedUnion {
        tag_field: String,
        variants: Vec<(String, ModelStructId)>,
    },
    /// Nullable type `T | null`.
    Nullable(Box<ModelType>),
    /// `Shared<T>` or `Json` shared plain-data island (`D18`): 1 value slot in parent `PackedStruct`,
    /// 1 dirty-bit path node, permanently shared (`rc == 255`) and frozen, `0` `SubtreeEscape` findings when read.
    Shared,
    /// Fallback untyped plain object/dictionary in permissive builds (`PUI101`/`PUI102`/`PUI104`/`PUI105`).
    PermissivePlain,
}

impl ModelType {
    #[must_use]
    pub fn is_scalar_or_string(&self) -> bool {
        matches!(
            self,
            Self::Number | Self::Boolean | Self::String | Self::StringEnum(_)
        ) || matches!(self, Self::Nullable(inner) if inner.is_scalar_or_string())
    }

    /// True when this value belongs to the single-owner (`rc == 1`) linear model tree!
    /// Notice `ModelType::Shared` is NOT linear (`rc == 255`), so passing it to ordinary code
    /// or `JSON.stringify` / `Object.keys` produces **zero** `PUI111` / `PUI120` / `PUI310` findings!
    #[must_use]
    pub fn is_linear_heap(&self) -> bool {
        !self.is_scalar_or_string() && !matches!(self, Self::Shared)
    }

    #[must_use]
    pub fn codec_slug(&self, structs: &[ModelStruct]) -> String {
        match self {
            Self::Number => "num".to_owned(),
            Self::Boolean => "bool".to_owned(),
            Self::String | Self::StringEnum(_) => "str".to_owned(),
            Self::Struct(id) => structs[*id].ts_name.clone(),
            Self::Array(inner) => format!("arr_{}", inner.codec_slug(structs)),
            Self::DiscriminatedUnion { variants, .. } => {
                let mut s = String::from("du");
                for (_, sid) in variants {
                    s.push('_');
                    s.push_str(&structs[*sid].ts_name);
                }
                s
            }
            Self::Nullable(inner) => format!("opt_{}", inner.codec_slug(structs)),
            Self::Shared => "shared".to_owned(),
            Self::PermissivePlain => "plain".to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModelStructField {
    pub name: String,
    pub ty: ModelType,
}

#[derive(Clone, Debug)]
pub struct ModelStruct {
    pub id: ModelStructId,
    pub original_name: String,
    pub ts_name: String,
    pub fields: Vec<ModelStructField>,
    pub tag_literal: Option<(String, String)>,
    /// Index into `ModelLayout::ts_schemas` (`Some` when `1..=64` fields).
    pub ts_schema_id: Option<u16>,
}

/// Mask domain: `0` is the root `Model`; `1..` are distinct linear array element types.
#[derive(Clone, Debug)]
pub struct MaskDomain {
    pub id: DomainId,
    pub name: String,
    pub root_type: ModelType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlatScalarKind {
    Number,
    Boolean,
    String,
}

#[derive(Clone, Debug)]
pub enum FlatArgShape {
    Scalar(FlatScalarKind),
    FlatRecord(Vec<(String, FlatScalarKind)>),
    /// `Result<OkT, ErrT>` discriminated flat record (`{ ok: boolean, value?, error? }`).
    ResultRecord {
        ok_fields: Vec<(String, FlatScalarKind)>,
        err_scalar: FlatScalarKind,
    },
}

#[derive(Clone, Debug)]
pub enum TxArgClassification {
    /// Clean flat scalar / string / flat record (`0` findings).
    Flat(FlatArgShape),
    /// Plain data, but non-flat (`T[]`, nested object, `Shared<T>`, tuple) -> `PUI220` (speed).
    NonFlatPlain,
    /// Not plain data (`Function`, `Draft`, `Focus`, `Map`, `Set`, `Date`, `class`, `symbol`) -> `PUI221` (meaning).
    NotPlainData(String),
}

/// Complete model layout, struct table, `TsStructSchema` table, mask domains, and `schema` hash.
#[derive(Clone, Debug)]
pub struct ModelLayout {
    pub root_type: Option<ModelType>,
    pub root_struct: Option<ModelStructId>,
    pub structs: Vec<ModelStruct>,
    pub ts_schemas: Vec<TsStructSchema>,
    pub domains: Vec<MaskDomain>,
    pub elem_type_to_domain: BTreeMap<ModelType, DomainId>,
    pub codec_types: BTreeSet<ModelType>,
    pub call_site_codec_types: BTreeMap<(ModuleId, u32), ModelType>,
    pub schema_hash: String,
}

impl ModelLayout {
    #[must_use]
    pub fn resolve_field_chain(&self, start: &ModelType, fields: &[String]) -> Option<ModelType> {
        let mut cur = start.clone();
        for f in fields {
            cur = self.resolve_single_field(&cur, f)?;
        }
        Some(cur)
    }

    #[must_use]
    pub fn resolve_single_field(&self, base: &ModelType, field: &str) -> Option<ModelType> {
        match base {
            ModelType::Struct(sid) => self.structs[*sid]
                .fields
                .iter()
                .find(|sf| sf.name == field)
                .map(|sf| sf.ty.clone()),
            ModelType::Nullable(inner) => self.resolve_single_field(inner, field),
            ModelType::DiscriminatedUnion {
                tag_field,
                variants,
            } => {
                if field == tag_field {
                    return Some(ModelType::String);
                }
                for (_, sid) in variants {
                    if let Some(sf) = self.structs[*sid].fields.iter().find(|sf| sf.name == field) {
                        return Some(sf.ty.clone());
                    }
                }
                None
            }
            ModelType::Array(_) if field == "length" => Some(ModelType::Number),
            ModelType::Shared => Some(ModelType::Shared),
            ModelType::PermissivePlain => Some(ModelType::PermissivePlain),
            _ => None,
        }
    }

    #[must_use]
    pub fn ts_field_type_for(&self, ty: &ModelType) -> TsFieldType {
        match ty {
            ModelType::Number => TsFieldType::Number,
            ModelType::Boolean => TsFieldType::Bool,
            ModelType::String | ModelType::StringEnum(_) => TsFieldType::Primitive,
            ModelType::Struct(sid) => self.structs[*sid]
                .ts_schema_id
                .map_or(TsFieldType::Any, TsFieldType::Nested),
            ModelType::Nullable(inner) => match inner.as_ref() {
                ModelType::Struct(sid) => self.structs[*sid]
                    .ts_schema_id
                    .map_or(TsFieldType::Any, TsFieldType::Nullable),
                ModelType::Number
                | ModelType::Boolean
                | ModelType::String
                | ModelType::StringEnum(_) => TsFieldType::Primitive,
                ModelType::Shared => TsFieldType::Shared,
                _ => TsFieldType::Any,
            },
            ModelType::DiscriminatedUnion { variants, .. } => {
                let mut ids = [0u16; 4];
                let mut len = 0usize;
                for (_, sid) in variants {
                    if let Some(sc_id) = self.structs[*sid].ts_schema_id
                        && len < 4
                    {
                        ids[len] = sc_id;
                        len += 1;
                    } else {
                        return TsFieldType::Any;
                    }
                }
                if len > 0 {
                    TsFieldType::Union {
                        ids,
                        len: len as u8,
                    }
                } else {
                    TsFieldType::Any
                }
            }
            ModelType::Array(elem) => match elem.as_ref() {
                ModelType::Struct(sid) => self.structs[*sid]
                    .ts_schema_id
                    .map_or(TsFieldType::Array, TsFieldType::NestedArray),
                ModelType::Number
                | ModelType::Boolean
                | ModelType::String
                | ModelType::StringEnum(_) => TsFieldType::PrimitiveArray,
                _ => TsFieldType::Array,
            },
            ModelType::Shared => TsFieldType::Shared,
            ModelType::PermissivePlain => TsFieldType::Any,
        }
    }

    #[must_use]
    pub fn ts_hint_for(&self, ty: &ModelType) -> TsTypeHint {
        match ty {
            ModelType::Number => TsTypeHint::Number,
            ModelType::Boolean => TsTypeHint::Bool,
            ModelType::String | ModelType::StringEnum(_) => TsTypeHint::Primitive,
            ModelType::Struct(sid) => self.structs[*sid]
                .ts_schema_id
                .map_or(TsTypeHint::Unknown, TsTypeHint::Struct),
            ModelType::Nullable(inner) => match inner.as_ref() {
                ModelType::Struct(sid) => self.structs[*sid]
                    .ts_schema_id
                    .map_or(TsTypeHint::Unknown, TsTypeHint::NullableStruct),
                ModelType::Number
                | ModelType::Boolean
                | ModelType::String
                | ModelType::StringEnum(_) => TsTypeHint::Primitive,
                ModelType::Shared => TsTypeHint::Shared,
                _ => TsTypeHint::Unknown,
            },
            ModelType::DiscriminatedUnion { variants, .. } => {
                let mut ids = [0u16; 4];
                let mut len = 0usize;
                for (_, sid) in variants {
                    if let Some(sc_id) = self.structs[*sid].ts_schema_id
                        && len < 4
                    {
                        ids[len] = sc_id;
                        len += 1;
                    } else {
                        return TsTypeHint::Unknown;
                    }
                }
                if len > 0 {
                    TsTypeHint::StructUnion {
                        ids,
                        len: len as u8,
                    }
                } else {
                    TsTypeHint::Unknown
                }
            }
            ModelType::Array(elem) => match elem.as_ref() {
                ModelType::Struct(sid) => self.structs[*sid]
                    .ts_schema_id
                    .map_or(TsTypeHint::Array, TsTypeHint::StructArray),
                ModelType::Number
                | ModelType::Boolean
                | ModelType::String
                | ModelType::StringEnum(_) => TsTypeHint::PrimitiveArray,
                _ => TsTypeHint::Array,
            },
            ModelType::Shared => TsTypeHint::Shared,
            ModelType::PermissivePlain => TsTypeHint::Unknown,
        }
    }

    #[must_use]
    pub fn shared_ts_schemas(&self) -> Option<Rc<[TsStructSchema]>> {
        (!self.ts_schemas.is_empty()).then(|| Rc::from(self.ts_schemas.clone().into_boxed_slice()))
    }
}

/// Unwrap `Focus<T>`, `Draft<T>`, `Owned<T>`, or `Readonly<T>` type wrapper (`(inner_type, wrapper_kind)`).
#[must_use]
pub(crate) fn unwrap_focus_or_draft(ty: &UiTypeExpr) -> (&UiTypeExpr, Option<&str>) {
    if let UiTypeExpr::Ref { name, args, .. } = ty
        && args.len() == 1
        && matches!(
            name.as_str(),
            "Focus" | "Draft" | "Owned" | "Readonly" | "NoInfer"
        )
    {
        let (inner, inner_kind) = unwrap_focus_or_draft(&args[0]);
        return (inner, inner_kind.or(Some(name.as_str())));
    }
    (ty, None)
}

/// Analyze the root `Model` type, verify `PUI101`–`PUI107`, build `TsStructSchema`s,
/// reorder `PackedStruct` object literals in `FunctionIr::ops` (`C5`), and compute `schema_hash`.
pub(crate) fn analyze_model(prog: &mut LinkedProgram, strict_mode: bool) -> ModelLayout {
    let mut analyzer = ModelAnalyzer {
        prog,
        strict_mode,
        structs: Vec::new(),
        iface_cache: BTreeMap::new(),
        visiting: BTreeSet::new(),
    };

    let root_expr = find_root_model_type_expr(analyzer.prog);
    let root_type = root_expr.and_then(|(mod_id, texpr)| {
        analyzer.resolve_model_type(mod_id, &texpr, &BTreeMap::new(), true)
    });

    // Also resolve explicit `<T>` type arguments on `decode<T>(...)`, `pack<T>(...)`,
    // `encode<T>(...)`, and `clone<T>(...)` call sites across `App` modules!
    let mut call_site_targets: Vec<(ModuleId, u32, UiTypeExpr)> = Vec::new();
    for (mid, m) in analyzer.prog.modules.iter().enumerate() {
        if m.role != ModuleRole::App {
            continue;
        }
        for (fid, func) in m.tree.functions.iter().enumerate() {
            let ops = &func.ops;
            for idx in 0..ops.len() {
                let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
                    ops[idx].op
                else {
                    continue;
                };
                if !matches!(
                    analyzer.prog.resolve_fn_closure_symbol(mid, fid, cv),
                    Some(ResolvedSymbol::Intrinsic(
                        crate::engine::compiler::ui::module_graph::IntrinsicKind::Decode
                            | crate::engine::compiler::ui::module_graph::IntrinsicKind::Pack
                            | crate::engine::compiler::ui::module_graph::IntrinsicKind::Encode
                            | crate::engine::compiler::ui::module_graph::IntrinsicKind::Clone
                    ))
                ) {
                    continue;
                }
                if idx + 1 < ops.len()
                    && let IrOp::UiMark(mark_id) = ops[idx + 1].op
                    && let Some(crate::engine::compiler::ui::front_end::UiMarkKind::CallTypeArgs(
                        ta_idx,
                    )) = m.tree.ui_meta.marks.get(mark_id as usize)
                    && let Some((tas, _)) = m.tree.ui_meta.call_type_args.get(*ta_idx as usize)
                    && let Some(first_ty) = tas.first()
                {
                    let (unwrapped, _) = unwrap_focus_or_draft(first_ty);
                    call_site_targets.push((mid, *ta_idx, unwrapped.clone()));
                }
            }
        }
    }
    let mut call_site_codec_types = BTreeMap::new();
    let mut extra_codec_types = BTreeSet::new();
    for (mid, ta_idx, texpr) in call_site_targets {
        if let Some(mty) = analyzer.resolve_model_type(mid, &texpr, &BTreeMap::new(), false) {
            extra_codec_types.insert(mty.clone());
            call_site_codec_types.insert((mid, ta_idx), mty);
        }
    }

    let root_struct = match &root_type {
        Some(ModelType::Struct(sid)) => Some(*sid),
        _ => None,
    };

    // Assign `ts_schema_id` (`0..`) to every `ModelStruct` with `1..=64` fields
    let mut structs = analyzer.structs;
    let mut ts_schemas = Vec::new();
    for s in &mut structs {
        if (1..=64).contains(&s.fields.len()) {
            let sid = ts_schemas.len() as u16;
            s.ts_schema_id = Some(sid);
            // Placeholder; populated once all `ts_schema_id`s are assigned
            ts_schemas.push(TsStructSchema {
                fields: Box::new([]),
            });
        }
    }

    let mut layout = ModelLayout {
        root_type: root_type.clone(),
        root_struct,
        structs,
        ts_schemas: Vec::new(),
        domains: Vec::new(),
        elem_type_to_domain: BTreeMap::new(),
        codec_types: extra_codec_types,
        call_site_codec_types,
        schema_hash: String::new(),
    };

    // Finalize `TsStructSchema` field types now that every `ts_schema_id` is assigned
    let mut built_schemas = Vec::with_capacity(ts_schemas.len());
    for s in &layout.structs {
        if s.ts_schema_id.is_some() {
            let fields: Vec<(Box<str>, TsFieldType)> = s
                .fields
                .iter()
                .map(|f| {
                    (
                        f.name.clone().into_boxed_str(),
                        layout.ts_field_type_for(&f.ty),
                    )
                })
                .collect();
            built_schemas.push(TsStructSchema {
                fields: fields.into_boxed_slice(),
            });
        }
    }
    layout.ts_schemas = built_schemas;

    // Build Mask Domains: Domain 0 = root `Model`; Domains `1..` = distinct linear array element types
    let dom0_ty = root_type.clone().unwrap_or(ModelType::Number);
    layout.domains.push(MaskDomain {
        id: 0,
        name: "Model".to_owned(),
        root_type: dom0_ty.clone(),
    });
    layout.codec_types.insert(dom0_ty.clone());
    collect_array_element_domains(&dom0_ty, &mut layout, &mut BTreeSet::new());

    // Compute deterministic FNV-1a structure hash (`Implementation §2.4`)
    let prefix = prog
        .app
        .as_ref()
        .and_then(|a| a.schema_override.as_deref())
        .unwrap_or("v1");
    let struct_sig = format_structural_signature(&dom0_ty, &layout.structs);
    let hash_val = fnv1a_32(format!("{prefix}:{struct_sig}").as_bytes());
    layout.schema_hash = format!("{prefix}:{hash_val:08x}");

    // Reorder object literals matching known `ModelStruct` field sets in `FunctionIr::ops` (`C5`)
    // and attach `ts_param_hints` / `ts_return_hint` on module functions!
    annotate_and_reorder_program_ir(prog, &layout);

    layout
}

fn find_root_model_type_expr(prog: &LinkedProgram) -> Option<(ModuleId, UiTypeExpr)> {
    if let Some(app) = &prog.app {
        // 1. Return type annotation on `init(): Model`
        if let Some(ResolvedSymbol::Helper(hid)) = app.init_sym {
            let h = &prog.helpers[hid];
            if let Some((_, ty)) = prog.modules[h.module_id]
                .tree
                .ui_meta
                .return_types
                .iter()
                .find(|(fid, _)| *fid == h.fn_id)
            {
                let (unwrapped, _) = unwrap_focus_or_draft(ty);
                return Some((h.module_id, unwrapped.clone()));
            }
        }
        // 2. First parameter annotation `m: Focus<Model>` on `view(m)`
        if let Some(ResolvedSymbol::Component(cid)) = app.view_sym {
            let c = &prog.components[cid];
            if let Some((_, _, ty)) = prog.modules[c.module_id]
                .tree
                .ui_meta
                .param_types
                .iter()
                .find(|(fid, pidx, _)| *fid == c.fn_id && *pidx == 0)
            {
                let (unwrapped, _) = unwrap_focus_or_draft(ty);
                return Some((c.module_id, unwrapped.clone()));
            }
        }
    }

    // 3. Fallback: `interface Model` or `type Model = ...` in entry module (or first `tx` param 0)
    let em = &prog.modules[prog.entry_module];
    if let Some(iface) = em
        .tree
        .ui_meta
        .interfaces
        .iter()
        .find(|i| i.name == "Model")
    {
        return Some((
            prog.entry_module,
            UiTypeExpr::Ref {
                name: "Model".to_owned(),
                args: Vec::new(),
                span: iface.span,
            },
        ));
    }
    if let Some(alias) = em
        .tree
        .ui_meta
        .type_aliases
        .iter()
        .find(|a| a.name == "Model")
    {
        return Some((prog.entry_module, alias.ty.clone()));
    }
    if let Some(first_tx) = prog.txs.first()
        && let Some((_, _, ty)) = prog.modules[first_tx.module_id]
            .tree
            .ui_meta
            .param_types
            .iter()
            .find(|(fid, pidx, _)| *fid == first_tx.body_fn_id && *pidx == 0)
    {
        let (unwrapped, _) = unwrap_focus_or_draft(ty);
        return Some((first_tx.module_id, unwrapped.clone()));
    }
    None
}

fn collect_array_element_domains(
    ty: &ModelType,
    layout: &mut ModelLayout,
    visited: &mut BTreeSet<ModelType>,
) {
    if !visited.insert(ty.clone()) {
        return;
    }
    match ty {
        ModelType::Struct(sid) => {
            let fields = layout.structs[*sid].fields.clone();
            for f in fields {
                collect_array_element_domains(&f.ty, layout, visited);
            }
        }
        ModelType::Array(elem) => {
            if matches!(
                elem.as_ref(),
                ModelType::Struct(_) | ModelType::DiscriminatedUnion { .. }
            ) && !layout.elem_type_to_domain.contains_key(elem.as_ref())
            {
                let dom_id = layout.domains.len();
                let name = elem.codec_slug(&layout.structs);
                layout.domains.push(MaskDomain {
                    id: dom_id,
                    name,
                    root_type: (**elem).clone(),
                });
                layout.elem_type_to_domain.insert((**elem).clone(), dom_id);
            }
            collect_array_element_domains(elem, layout, visited);
        }
        ModelType::DiscriminatedUnion { variants, .. } => {
            let sids: Vec<ModelStructId> = variants.iter().map(|(_, s)| *s).collect();
            for sid in sids {
                collect_array_element_domains(&ModelType::Struct(sid), layout, visited);
            }
        }
        ModelType::Nullable(inner) => collect_array_element_domains(inner, layout, visited),
        _ => {}
    }
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn format_structural_signature(ty: &ModelType, structs: &[ModelStruct]) -> String {
    let mut visiting = BTreeSet::new();
    format_structural_signature_inner(ty, structs, &mut visiting)
}

fn format_structural_signature_inner(
    ty: &ModelType,
    structs: &[ModelStruct],
    visiting: &mut BTreeSet<ModelStructId>,
) -> String {
    match ty {
        ModelType::Number => "n".to_owned(),
        ModelType::Boolean => "b".to_owned(),
        ModelType::String => "s".to_owned(),
        ModelType::StringEnum(vals) => format!("e({})", vals.join("|")),
        ModelType::Shared => "shared".to_owned(),
        ModelType::PermissivePlain => "plain".to_owned(),
        ModelType::Nullable(inner) => format!(
            "?{}",
            format_structural_signature_inner(inner, structs, visiting)
        ),
        ModelType::Array(elem) => format!(
            "[{}]",
            format_structural_signature_inner(elem, structs, visiting)
        ),
        ModelType::Struct(sid) => {
            if !visiting.insert(*sid) {
                return format!("$rec({})", structs[*sid].original_name);
            }
            let parts: Vec<String> = structs[*sid]
                .fields
                .iter()
                .map(|f| {
                    format!(
                        "{}:{}",
                        f.name,
                        format_structural_signature_inner(&f.ty, structs, visiting)
                    )
                })
                .collect();
            visiting.remove(sid);
            format!("{{{}}}", parts.join(","))
        }
        ModelType::DiscriminatedUnion {
            tag_field,
            variants,
        } => {
            let parts: Vec<String> = variants
                .iter()
                .map(|(tag, sid)| {
                    format!(
                        "{tag}=>{}",
                        format_structural_signature_inner(
                            &ModelType::Struct(*sid),
                            structs,
                            visiting
                        )
                    )
                })
                .collect();
            format!("u({tag_field};{})", parts.join("|"))
        }
    }
}

struct ModelAnalyzer<'a> {
    prog: &'a mut LinkedProgram,
    strict_mode: bool,
    structs: Vec<ModelStruct>,
    iface_cache: BTreeMap<String, ModelStructId>,
    visiting: BTreeSet<String>,
}

impl<'a> ModelAnalyzer<'a> {
    pub(crate) fn resolve_model_type(
        &mut self,
        mod_id: ModuleId,
        ty: &UiTypeExpr,
        subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
        emit_diags: bool,
    ) -> Option<ModelType> {
        let (ty, _) = unwrap_focus_or_draft(ty);
        match ty {
            UiTypeExpr::Number(_) | UiTypeExpr::NumberLit(_, _) => Some(ModelType::Number),
            UiTypeExpr::Boolean(_) | UiTypeExpr::BoolLit(_, _) => Some(ModelType::Boolean),
            UiTypeExpr::String(_) => Some(ModelType::String),
            UiTypeExpr::StringLit(s, _) => Some(ModelType::StringEnum(vec![s.clone()])),
            UiTypeExpr::Null(_) | UiTypeExpr::Undefined(_) => {
                Some(ModelType::Nullable(Box::new(ModelType::String)))
            }
            UiTypeExpr::Any(sp) | UiTypeExpr::Unknown(sp) => {
                if emit_diags {
                    let usp = self.prog.span_of(mod_id, *sp);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI103",
                        self.strict_mode,
                        usp,
                        "`any` and `unknown` have no packed layout outside `Shared<T>`.",
                        "Declare a concrete `interface` or wrap the field in `Shared<T>`.",
                    ));
                }
                Some(ModelType::PermissivePlain)
            }
            UiTypeExpr::BigInt(sp) | UiTypeExpr::Symbol(sp) | UiTypeExpr::Function { span: sp } => {
                if emit_diags {
                    let usp = self.prog.span_of(mod_id, *sp);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI103",
                        self.strict_mode,
                        usp.clone(),
                        "Functions, symbols, and bigints have no packed layout outside `Shared<T>`.",
                        "Wrap the field in `Shared<T>` or keep plain data in `Model`.",
                    ));
                    self.prog.diagnostics.push(UiDiagnostic::note(
                        "PUI130",
                        usp,
                        "This value cannot be saved by the model codec; on restore, reload, or recovery it receives its `init` value.",
                        "Keep plain data in the model if this value should survive a restore.",
                    ));
                }
                Some(ModelType::PermissivePlain)
            }
            UiTypeExpr::Tuple { elems, span } => {
                for e in elems {
                    let _ = self.resolve_model_type(mod_id, e, subst, emit_diags);
                }
                if emit_diags {
                    let usp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI105",
                        self.strict_mode,
                        usp,
                        "Tuple types in the linear model tree inflate to untyped arrays.",
                        "Replace the tuple with a named `interface`, or wrap it in `Shared<[...]>`. ",
                    ));
                }
                Some(ModelType::PermissivePlain)
            }
            UiTypeExpr::Array { elem, .. } => {
                let inner = self
                    .resolve_model_type(mod_id, elem, subst, emit_diags)
                    .unwrap_or(ModelType::PermissivePlain);
                Some(ModelType::Array(Box::new(inner)))
            }
            UiTypeExpr::Object { members, span } => {
                let key = format!(
                    "anon_{mod_id}_{}_{}",
                    span.start.byte_offset,
                    subst_sig(subst)
                );
                let name = format!("__Anon_{mod_id}_{}", span.start.byte_offset);
                self.build_struct_from_members(
                    mod_id, &key, &name, members, subst, *span, emit_diags,
                )
            }
            UiTypeExpr::Union(arms, span) => {
                self.resolve_union_type(mod_id, arms, subst, *span, emit_diags)
            }
            UiTypeExpr::Intersection(arms, span) => {
                let mut merged = Vec::new();
                for arm in arms {
                    self.collect_object_members(mod_id, arm, subst, &mut merged);
                }
                let key = format!("inter_{mod_id}_{}", span.start.byte_offset);
                let name = format!("__Inter_{mod_id}_{}", span.start.byte_offset);
                self.build_struct_from_members(
                    mod_id, &key, &name, &merged, subst, *span, emit_diags,
                )
            }
            UiTypeExpr::Ref { name, args, span } => {
                // 0. Generic type parameter substitution?
                if args.is_empty()
                    && let Some((arg_mod, arg_ty)) = subst.get(name).cloned()
                {
                    return self.resolve_model_type(arg_mod, &arg_ty, &BTreeMap::new(), emit_diags);
                }

                // 1. `Shared<T>` or `Json` (`D18`)
                if name == "Shared" {
                    if let Some(inner) = args.first() {
                        self.validate_shared_plain_data(
                            mod_id,
                            inner,
                            subst,
                            &mut BTreeSet::new(),
                            emit_diags,
                        );
                    }
                    return Some(ModelType::Shared);
                }
                if name == "Json" {
                    return Some(ModelType::Shared);
                }

                // 2. `Array<T>` / `ReadonlyArray<T>`
                if matches!(name.as_str(), "Array" | "ReadonlyArray") && args.len() == 1 {
                    let inner = self
                        .resolve_model_type(mod_id, &args[0], subst, emit_diags)
                        .unwrap_or(ModelType::PermissivePlain);
                    return Some(ModelType::Array(Box::new(inner)));
                }

                // 3. Typed arrays (`PUI107` speed)
                if matches!(
                    name.as_str(),
                    "Float32Array"
                        | "Float64Array"
                        | "Int32Array"
                        | "Uint32Array"
                        | "Int16Array"
                        | "Uint16Array"
                        | "Int8Array"
                        | "Uint8Array"
                        | "Uint8ClampedArray"
                ) {
                    if emit_diags {
                        let usp = self.prog.span_of(mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::for_code(
                            "PUI107",
                            self.strict_mode,
                            usp,
                            format!(
                                "`{name}` inside the linear `Model` tree prevents `PackedStruct` reuse."
                            ),
                            format!(
                                "Declare a top-level numeric workspace `const buf = buffer({name}, N);` instead."
                            ),
                        ));
                    }
                    return Some(ModelType::PermissivePlain);
                }

                // 4. `Record<K, V>` (`PUI104` speed in linear tree)
                if name == "Record" {
                    if let Some(val_arg) = args.get(1) {
                        let _ = self.resolve_model_type(mod_id, val_arg, subst, emit_diags);
                    }
                    if emit_diags {
                        let usp = self.prog.span_of(mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::for_code(
                            "PUI104",
                            self.strict_mode,
                            usp,
                            "`Record<K, V>` has an open key set and no fixed `PackedStruct` layout.",
                            "Declare an explicit `interface`, or wrap the dictionary in `Shared<Record<string, V>>`.",
                        ));
                    }
                    return Some(ModelType::PermissivePlain);
                }

                // 5. Non-plain built-in classes (`PUI103` meaning)
                if matches!(
                    name.as_str(),
                    "Map"
                        | "Set"
                        | "WeakMap"
                        | "WeakSet"
                        | "Date"
                        | "RegExp"
                        | "Promise"
                        | "Error"
                        | "Function"
                        | "ArrayBuffer"
                        | "SharedArrayBuffer"
                        | "DataView"
                ) {
                    if emit_diags {
                        let usp = self.prog.span_of(mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::for_code(
                            "PUI103",
                            self.strict_mode,
                            usp.clone(),
                            format!("`{name}` has no packed layout outside `Shared<T>`."),
                            format!("Wrap in `Shared<{name}>` or use plain interfaces/arrays in `Model`."),
                        ));
                        self.prog.diagnostics.push(UiDiagnostic::note(
                            "PUI130",
                            usp,
                            format!("`{name}` cannot be saved by the model codec; on restore, reload, or recovery it receives its `init` value."),
                            "Keep plain data in the model and rebuild the object from it if it should survive a restore.",
                        ));
                    }
                    return Some(ModelType::PermissivePlain);
                }

                // 6. Resolve named `interface`, `type` alias, or `enum` across the linked module graph!
                let Some(resolved) = self.prog.resolve_type_name(mod_id, name) else {
                    // Check if `name` is a declared `class` in `mod_id`
                    if self.prog.modules[mod_id]
                        .tree
                        .ui_meta
                        .classes
                        .iter()
                        .any(|(cn, _, _)| cn == name)
                    {
                        if emit_diags {
                            let usp = self.prog.span_of(mod_id, *span);
                            self.prog.diagnostics.push(UiDiagnostic::for_code(
                                "PUI103",
                                self.strict_mode,
                                usp.clone(),
                                format!("Class `{name}` instance has no packed layout outside `Shared<T>`."),
                                format!("Wrap in `Shared<{name}>` or use a plain `interface`."),
                            ));
                            self.prog.diagnostics.push(UiDiagnostic::note(
                                "PUI130",
                                usp,
                                format!("Class `{name}` instance cannot be saved by the model codec; on restore, reload, or recovery it receives its `init` value."),
                                "Keep plain data in the model and rebuild the class instance from it if it should survive a restore.",
                            ));
                        }
                        return Some(ModelType::PermissivePlain);
                    }
                    return Some(ModelType::PermissivePlain);
                };

                match resolved {
                    ResolvedTypeRef::Enum(emod, eidx) => {
                        let is_string_enum = self.prog.modules[emod].tree.ui_meta.enums[eidx]
                            .members
                            .iter()
                            .any(|(_, v)| {
                                matches!(
                                    v,
                                    crate::engine::compiler::ui::front_end::UiEnumMemberVal::String(
                                        _
                                    )
                                )
                            });
                        Some(if is_string_enum {
                            ModelType::String
                        } else {
                            ModelType::Number
                        })
                    }
                    ResolvedTypeRef::TypeAlias(amod, aidx) => {
                        let (alias_name, tparams, target_ty) = {
                            let a = &self.prog.modules[amod].tree.ui_meta.type_aliases[aidx];
                            (a.name.clone(), a.type_params.clone(), a.ty.clone())
                        };
                        if alias_name == "Json" {
                            return Some(ModelType::Shared);
                        }
                        let cyc_key = format!("alias:{amod}:{aidx}:{}", args_sig(args));
                        if !self.visiting.insert(cyc_key.clone()) {
                            return Some(ModelType::PermissivePlain);
                        }
                        let child_subst = bind_type_params(&tparams, args, mod_id, subst, amod);
                        let res =
                            self.resolve_model_type(amod, &target_ty, &child_subst, emit_diags);
                        self.visiting.remove(&cyc_key);
                        res
                    }
                    ResolvedTypeRef::Interface(imod, iidx) => {
                        let (iname, tparams, extends, members, ispan) = {
                            let iface = &self.prog.modules[imod].tree.ui_meta.interfaces[iidx];
                            (
                                iface.name.clone(),
                                iface.type_params.clone(),
                                iface.extends.clone(),
                                iface.members.clone(),
                                iface.span,
                            )
                        };
                        let child_subst = bind_type_params(&tparams, args, mod_id, subst, imod);
                        let cache_key = format!("iface:{imod}:{iidx}:{}", subst_sig(&child_subst));
                        if let Some(&sid) = self.iface_cache.get(&cache_key) {
                            return Some(ModelType::Struct(sid));
                        }
                        if !self.visiting.insert(cache_key.clone()) {
                            return Some(ModelType::PermissivePlain);
                        }
                        let mut all_members = Vec::new();
                        for ext in &extends {
                            self.collect_object_members(imod, ext, &child_subst, &mut all_members);
                        }
                        all_members.extend(members);
                        let res = self.build_struct_from_members(
                            imod,
                            &cache_key,
                            &iname,
                            &all_members,
                            &child_subst,
                            ispan,
                            emit_diags,
                        );
                        self.visiting.remove(&cache_key);
                        res
                    }
                    ResolvedTypeRef::Namespace(_) => Some(ModelType::PermissivePlain),
                }
            }
            UiTypeExpr::Other { span, .. } | UiTypeExpr::Void(span) | UiTypeExpr::Never(span) => {
                if emit_diags {
                    let usp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::for_code(
                        "PUI104",
                        self.strict_mode,
                        usp,
                        "Computed or non-data type has no static `PackedStruct` layout.",
                        "Declare a concrete `interface` or wrap dynamic plain data in `Shared<T>`.",
                    ));
                }
                Some(ModelType::PermissivePlain)
            }
        }
    }

    /// Validate that `T` inside `Shared<T>` is plain encodable data (`PUI103` meaning check ONLY;
    /// `Record`, tuples, optional properties, `>64` fields, and `Json` are 100% legal inside `Shared<T>`!).
    fn validate_shared_plain_data(
        &mut self,
        mod_id: ModuleId,
        ty: &UiTypeExpr,
        subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
        seen: &mut BTreeSet<String>,
        emit_diags: bool,
    ) {
        if !emit_diags {
            return;
        }
        let (ty, _) = unwrap_focus_or_draft(ty);
        match ty {
            UiTypeExpr::Number(_)
            | UiTypeExpr::Boolean(_)
            | UiTypeExpr::String(_)
            | UiTypeExpr::Null(_)
            | UiTypeExpr::Undefined(_)
            | UiTypeExpr::StringLit(_, _)
            | UiTypeExpr::NumberLit(_, _)
            | UiTypeExpr::BoolLit(_, _) => {}
            UiTypeExpr::Any(_) | UiTypeExpr::Unknown(_) => {
                // `D18` revised: `Shared<T>` may hold any type without a finding.
            }
            UiTypeExpr::BigInt(sp) | UiTypeExpr::Symbol(sp) | UiTypeExpr::Function { span: sp } => {
                let usp = self.prog.span_of(mod_id, *sp);
                self.prog.diagnostics.push(UiDiagnostic::note(
                    "PUI130",
                    usp,
                    "Functions, symbols, and bigints inside `Shared<T>` cannot be saved; on restore, reload, or recovery the field receives its `init` value.",
                    "Keep plain data in the model if this value should survive a restore.",
                ));
            }
            UiTypeExpr::Array { elem, .. } => {
                self.validate_shared_plain_data(mod_id, elem, subst, seen, emit_diags);
            }
            UiTypeExpr::Tuple { elems, .. }
            | UiTypeExpr::Union(elems, _)
            | UiTypeExpr::Intersection(elems, _) => {
                for e in elems {
                    self.validate_shared_plain_data(mod_id, e, subst, seen, emit_diags);
                }
            }
            UiTypeExpr::Object { members, .. } => {
                for m in members {
                    match m {
                        UiObjectMember::Property { ty: pty, .. }
                        | UiObjectMember::IndexSignature { val_ty: pty, .. } => {
                            self.validate_shared_plain_data(mod_id, pty, subst, seen, emit_diags);
                        }
                        UiObjectMember::NonPlain { desc, span } => {
                            let usp = self.prog.span_of(mod_id, *span);
                            self.prog.diagnostics.push(UiDiagnostic::note(
                                "PUI130",
                                usp,
                                format!("Non-plain `{desc}` member inside `Shared<T>` cannot be saved; on restore it receives its `init` value."),
                                "Keep plain data in the model if this value should survive a restore.",
                            ));
                        }
                        UiObjectMember::MappedType { .. } => {}
                    }
                }
            }
            UiTypeExpr::Ref { name, args, span } => {
                if args.is_empty()
                    && let Some((amod, aty)) = subst.get(name).cloned()
                {
                    self.validate_shared_plain_data(amod, &aty, &BTreeMap::new(), seen, emit_diags);
                    return;
                }
                if matches!(name.as_str(), "Json" | "Shared") {
                    if let Some(a0) = args.first() {
                        self.validate_shared_plain_data(mod_id, a0, subst, seen, emit_diags);
                    }
                    return;
                }
                if matches!(
                    name.as_str(),
                    "Map"
                        | "Set"
                        | "WeakMap"
                        | "WeakSet"
                        | "Date"
                        | "RegExp"
                        | "Promise"
                        | "Error"
                        | "Function"
                ) || self.prog.modules[mod_id]
                    .tree
                    .ui_meta
                    .classes
                    .iter()
                    .any(|(cn, _, _)| cn == name)
                {
                    let usp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::note(
                        "PUI130",
                        usp,
                        format!("`{name}` inside `Shared<T>` cannot be saved; on restore, reload, or recovery the field receives its `init` value."),
                        "Keep plain data in the model and rebuild this object from it if it should survive a restore.",
                    ));
                    return;
                }
                for a in args {
                    self.validate_shared_plain_data(mod_id, a, subst, seen, emit_diags);
                }
                if let Some(resolved) = self.prog.resolve_type_name(mod_id, name) {
                    let key = format!("{resolved:?}:{}", args_sig(args));
                    if !seen.insert(key) {
                        return;
                    }
                    match resolved {
                        ResolvedTypeRef::TypeAlias(amod, aidx) => {
                            let (tparams, target_ty) = {
                                let a = &self.prog.modules[amod].tree.ui_meta.type_aliases[aidx];
                                (a.type_params.clone(), a.ty.clone())
                            };
                            let csubst = bind_type_params(&tparams, args, mod_id, subst, amod);
                            self.validate_shared_plain_data(
                                amod, &target_ty, &csubst, seen, emit_diags,
                            );
                        }
                        ResolvedTypeRef::Interface(imod, iidx) => {
                            let (tparams, members) = {
                                let i = &self.prog.modules[imod].tree.ui_meta.interfaces[iidx];
                                (i.type_params.clone(), i.members.clone())
                            };
                            let csubst = bind_type_params(&tparams, args, mod_id, subst, imod);
                            for m in &members {
                                if let UiObjectMember::Property { ty: pty, .. }
                                | UiObjectMember::IndexSignature { val_ty: pty, .. } = m
                                {
                                    self.validate_shared_plain_data(
                                        imod, pty, &csubst, seen, emit_diags,
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            UiTypeExpr::Other { .. } | UiTypeExpr::Void(_) | UiTypeExpr::Never(_) => {}
        }
    }

    fn collect_object_members(
        &self,
        mod_id: ModuleId,
        ty: &UiTypeExpr,
        subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
        out: &mut Vec<UiObjectMember>,
    ) {
        match ty {
            UiTypeExpr::Object { members, .. } => out.extend(members.iter().cloned()),
            UiTypeExpr::Ref { name, args, .. } => {
                if let Some(ResolvedTypeRef::Interface(imod, iidx)) =
                    self.prog.resolve_type_name(mod_id, name)
                {
                    let (tparams, extends, members) = {
                        let iface = &self.prog.modules[imod].tree.ui_meta.interfaces[iidx];
                        (
                            iface.type_params.clone(),
                            iface.extends.clone(),
                            iface.members.clone(),
                        )
                    };
                    let csubst = bind_type_params(&tparams, args, mod_id, subst, imod);
                    for ext in &extends {
                        self.collect_object_members(imod, ext, &csubst, out);
                    }
                    out.extend(members);
                }
            }
            _ => {}
        }
    }

    fn build_struct_from_members(
        &mut self,
        mod_id: ModuleId,
        cache_key: &str,
        display_name: &str,
        members: &[UiObjectMember],
        subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
        span: Span,
        emit_diags: bool,
    ) -> Option<ModelType> {
        let sid = self.structs.len();
        let ts_name = format!("{}_{sid}", sanitize_type_ident(display_name));
        self.structs.push(ModelStruct {
            id: sid,
            original_name: display_name.to_owned(),
            ts_name,
            fields: Vec::new(),
            tag_literal: None,
            ts_schema_id: None,
        });
        self.iface_cache.insert(cache_key.to_owned(), sid);

        let mut fields = Vec::new();
        let mut tag_literal: Option<(String, String)> = None;

        for member in members {
            match member {
                UiObjectMember::Property {
                    name,
                    ty,
                    optional,
                    span: pspan,
                    ..
                } => {
                    if *optional && emit_diags {
                        let usp = self.prog.span_of(mod_id, *pspan);
                        let raw = &self.prog.modules[mod_id].raw_source;
                        let ty_sp = ty.span();
                        let ty_text = raw
                            .get(ty_sp.start.byte_offset..ty_sp.end.byte_offset)
                            .unwrap_or("unknown")
                            .trim();
                        let fix = UiFixEdit {
                            description: format!("Make `{name}` explicitly nullable (`| null`)"),
                            span: usp.clone(),
                            replacement: format!("{name}: {ty_text} | null"),
                        };
                        self.prog.diagnostics.push(
                            UiDiagnostic::for_code(
                                "PUI101",
                                self.strict_mode,
                                usp,
                                format!(
                                    "Optional property `{name}?` in `{display_name}` disables fixed-slot `PackedStruct` layout."
                                ),
                                format!("Write `{name}: {ty_text} | null` instead."),
                            )
                            .with_fix(fix),
                        );
                    }
                    let mut fty = self
                        .resolve_model_type(mod_id, ty, subst, emit_diags)
                        .unwrap_or(ModelType::PermissivePlain);
                    if tag_literal.is_none() {
                        match ty {
                            UiTypeExpr::StringLit(lit, _) => {
                                tag_literal = Some((name.clone(), lit.clone()));
                            }
                            UiTypeExpr::BoolLit(b, _) => {
                                tag_literal = Some((name.clone(), b.to_string()));
                            }
                            _ => {}
                        }
                    }
                    if *optional && !matches!(fty, ModelType::Nullable(_)) {
                        fty = ModelType::Nullable(Box::new(fty));
                    }
                    if !fields.iter().any(|f: &ModelStructField| f.name == *name) {
                        fields.push(ModelStructField {
                            name: name.clone(),
                            ty: fty,
                        });
                    }
                }
                UiObjectMember::IndexSignature {
                    val_ty,
                    span: ispan,
                } => {
                    let _ = self.resolve_model_type(mod_id, val_ty, subst, emit_diags);
                    if emit_diags {
                        let usp = self.prog.span_of(mod_id, *ispan);
                        self.prog.diagnostics.push(UiDiagnostic::for_code(
                            "PUI104",
                            self.strict_mode,
                            usp,
                            format!(
                                "Index signature in `{display_name}` has no fixed `PackedStruct` field layout."
                            ),
                            "Replace with named `interface` properties, or wrap in `Shared<Record<string, V>>`.",
                        ));
                    }
                }
                UiObjectMember::MappedType { span: mspan } => {
                    if emit_diags {
                        let usp = self.prog.span_of(mod_id, *mspan);
                        self.prog.diagnostics.push(UiDiagnostic::for_code(
                            "PUI104",
                            self.strict_mode,
                            usp,
                            format!(
                                "Mapped type in `{display_name}` has no fixed `PackedStruct` layout."
                            ),
                            "Declare explicit fields on an `interface`, or wrap in `Shared<T>`.",
                        ));
                    }
                }
                UiObjectMember::NonPlain { desc, span: nspan } => {
                    if emit_diags {
                        let usp = self.prog.span_of(mod_id, *nspan);
                        self.prog.diagnostics.push(UiDiagnostic::for_code(
                            "PUI103",
                            self.strict_mode,
                            usp.clone(),
                            format!(
                                "Method or accessor `{desc}` in `{display_name}` has no packed layout outside `Shared<T>`."
                            ),
                            "Move helper behavior to standalone functions, or wrap the field in `Shared<T>`.",
                        ));
                        self.prog.diagnostics.push(UiDiagnostic::note(
                            "PUI130",
                            usp,
                            format!(
                                "Method or accessor `{desc}` in `{display_name}` cannot be saved by the model codec."
                            ),
                            "Keep plain data in the model if it should survive a restore.",
                        ));
                    }
                }
            }
        }

        if fields.len() > 64 && emit_diags {
            let usp = self.prog.span_of(mod_id, span);
            self.prog.diagnostics.push(UiDiagnostic::for_code(
                "PUI102",
                self.strict_mode,
                usp,
                format!(
                    "`{display_name}` has {} fields, exceeding the 64-field `PackedStruct` limit.",
                    fields.len()
                ),
                "Group related fields into nested sub-interfaces (e.g. `clock: ClockState`, `settings: SettingsState`).",
            ));
        }

        self.structs[sid].fields = fields;
        self.structs[sid].tag_literal = tag_literal;
        Some(ModelType::Struct(sid))
    }

    fn resolve_union_type(
        &mut self,
        mod_id: ModuleId,
        arms: &[UiTypeExpr],
        subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
        _span: Span,
        emit_diags: bool,
    ) -> Option<ModelType> {
        let mut has_null = false;
        let mut non_null_arms = Vec::new();
        for arm in arms {
            let (u, _) = unwrap_focus_or_draft(arm);
            if is_pure_nullish_type(self.prog, mod_id, u, subst, 0) {
                has_null = true;
            } else {
                non_null_arms.push(u.clone());
            }
        }
        if non_null_arms.is_empty() {
            return Some(ModelType::Nullable(Box::new(ModelType::String)));
        }

        let mut resolved = Vec::with_capacity(non_null_arms.len());
        for a in &non_null_arms {
            if let Some(mut t) = self.resolve_model_type(mod_id, a, subst, emit_diags) {
                while let ModelType::Nullable(inner) = t {
                    has_null = true;
                    t = *inner;
                }
                resolved.push(t);
            }
        }
        if resolved.is_empty() {
            return Some(ModelType::PermissivePlain);
        }

        let core = if resolved.len() == 1 {
            resolved.into_iter().next().unwrap()
        } else if resolved
            .iter()
            .all(|t| matches!(t, ModelType::StringEnum(_) | ModelType::String))
        {
            let mut lits = Vec::new();
            let mut any_wide_str = false;
            for t in resolved {
                match t {
                    ModelType::StringEnum(vs) => {
                        for s in vs {
                            if !lits.contains(&s) {
                                lits.push(s);
                            }
                        }
                    }
                    _ => any_wide_str = true,
                }
            }
            if any_wide_str {
                ModelType::String
            } else {
                ModelType::StringEnum(lits)
            }
        } else if resolved.iter().all(|t| matches!(t, ModelType::Boolean)) {
            ModelType::Boolean
        } else if resolved.iter().all(|t| matches!(t, ModelType::Number)) {
            ModelType::Number
        } else if resolved.iter().all(|t| {
            matches!(
                t,
                ModelType::Struct(_) | ModelType::DiscriminatedUnion { .. }
            )
        }) {
            // Resolve each arm as a struct variant of a discriminated union!
            let mut resolved_arms = Vec::new();
            for t in resolved {
                match t {
                    ModelType::Struct(sid) => resolved_arms.push(sid),
                    ModelType::DiscriminatedUnion { variants, .. } => {
                        for (_, sid) in variants {
                            resolved_arms.push(sid);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            if resolved_arms.is_empty() {
                return Some(ModelType::PermissivePlain);
            }
            let tag_field = self.structs[resolved_arms[0]]
                .tag_literal
                .as_ref()
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| "kind".to_owned());
            let mut variants = Vec::with_capacity(resolved_arms.len());
            for (i, sid) in resolved_arms.into_iter().enumerate() {
                let tag_val = self.structs[sid]
                    .tag_literal
                    .as_ref()
                    .filter(|(k, _)| *k == tag_field)
                    .map_or_else(|| format!("v{i}"), |(_, v)| v.clone());
                variants.push((tag_val, sid));
            }
            ModelType::DiscriminatedUnion {
                tag_field,
                variants,
            }
        } else {
            ModelType::PermissivePlain
        };

        Some(if has_null && !matches!(core, ModelType::Nullable(_)) {
            ModelType::Nullable(Box::new(core))
        } else {
            core
        })
    }
}

fn is_pure_nullish_type(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    ty: &UiTypeExpr,
    subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
    depth: u8,
) -> bool {
    if depth >= 16 {
        return false;
    }
    let (u, _) = unwrap_focus_or_draft(ty);
    match u {
        UiTypeExpr::Null(_) | UiTypeExpr::Undefined(_) => true,
        UiTypeExpr::Union(arms, _) => {
            !arms.is_empty()
                && arms
                    .iter()
                    .all(|a| is_pure_nullish_type(prog, mod_id, a, subst, depth + 1))
        }
        UiTypeExpr::Ref { name, args, .. } => {
            if args.is_empty()
                && let Some((amod, aty)) = subst.get(name)
            {
                return is_pure_nullish_type(prog, *amod, aty, &BTreeMap::new(), depth + 1);
            }
            if let Some(ResolvedTypeRef::TypeAlias(amod, aidx)) =
                prog.resolve_type_name(mod_id, name)
            {
                let a = &prog.modules[amod].tree.ui_meta.type_aliases[aidx];
                let csubst = bind_type_params(&a.type_params, args, mod_id, subst, amod);
                return is_pure_nullish_type(prog, amod, &a.ty, &csubst, depth + 1);
            }
            false
        }
        _ => false,
    }
}

fn bind_type_params(
    tparams: &[UiTypeParam],
    args: &[UiTypeExpr],
    caller_mod: ModuleId,
    caller_subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
    decl_mod: ModuleId,
) -> BTreeMap<String, (ModuleId, UiTypeExpr)> {
    let mut out = BTreeMap::new();
    for (i, tp) in tparams.iter().enumerate() {
        if let Some(arg) = args.get(i) {
            if let UiTypeExpr::Ref {
                name,
                args: inner_args,
                ..
            } = arg
                && inner_args.is_empty()
                && let Some(bound) = caller_subst.get(name)
            {
                out.insert(tp.name.clone(), bound.clone());
            } else {
                out.insert(tp.name.clone(), (caller_mod, arg.clone()));
            }
        } else if let Some(def) = &tp.default {
            out.insert(tp.name.clone(), (decl_mod, def.clone()));
        }
    }
    out
}

fn subst_sig(subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>) -> String {
    if subst.is_empty() {
        return String::new();
    }
    subst
        .iter()
        .map(|(k, (m, t))| format!("{k}={m}:{t:?}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn args_sig(args: &[UiTypeExpr]) -> String {
    args.iter()
        .map(|a| format!("{a:?}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn sanitize_type_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

// ============================================================================
// Transaction Parameter Classification (`PUI220` speed vs `PUI221` meaning)
// ============================================================================

pub(crate) fn classify_tx_arg_type(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    ty: &UiTypeExpr,
    subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
) -> TxArgClassification {
    let (_, wrapper) = unwrap_focus_or_draft(ty);
    if matches!(wrapper, Some("Draft" | "Focus")) {
        return TxArgClassification::NotPlainData(format!("`{}` reference", wrapper.unwrap()));
    }
    let (ty, _) = unwrap_focus_or_draft(ty);
    match ty {
        UiTypeExpr::Number(_) | UiTypeExpr::NumberLit(_, _) => {
            TxArgClassification::Flat(FlatArgShape::Scalar(FlatScalarKind::Number))
        }
        UiTypeExpr::Boolean(_) | UiTypeExpr::BoolLit(_, _) => {
            TxArgClassification::Flat(FlatArgShape::Scalar(FlatScalarKind::Boolean))
        }
        UiTypeExpr::String(_) | UiTypeExpr::StringLit(_, _) => {
            TxArgClassification::Flat(FlatArgShape::Scalar(FlatScalarKind::String))
        }
        UiTypeExpr::Function { .. } => {
            TxArgClassification::NotPlainData("function callback".to_owned())
        }
        UiTypeExpr::Symbol(_) | UiTypeExpr::BigInt(_) => {
            TxArgClassification::NotPlainData("symbol/bigint".to_owned())
        }
        UiTypeExpr::Array { elem, .. } => match classify_tx_arg_type(prog, mod_id, elem, subst) {
            TxArgClassification::NotPlainData(why) => TxArgClassification::NotPlainData(why),
            _ => TxArgClassification::NonFlatPlain,
        },
        UiTypeExpr::Tuple { elems, .. } => {
            for e in elems {
                if let TxArgClassification::NotPlainData(why) =
                    classify_tx_arg_type(prog, mod_id, e, subst)
                {
                    return TxArgClassification::NotPlainData(why);
                }
            }
            TxArgClassification::NonFlatPlain
        }
        UiTypeExpr::Union(arms, _) => {
            let mut uniform_scalar: Option<FlatScalarKind> = None;
            let mut all_same_scalar = true;
            let mut non_null_count = 0usize;
            for a in arms {
                if is_pure_nullish_type(prog, mod_id, a, subst, 0) {
                    continue;
                }
                non_null_count += 1;
                match classify_tx_arg_type(prog, mod_id, a, subst) {
                    TxArgClassification::NotPlainData(why) => {
                        return TxArgClassification::NotPlainData(why);
                    }
                    TxArgClassification::Flat(FlatArgShape::Scalar(sc)) => {
                        if let Some(prev) = uniform_scalar {
                            if prev != sc {
                                all_same_scalar = false;
                            }
                        } else {
                            uniform_scalar = Some(sc);
                        }
                    }
                    _ => {
                        all_same_scalar = false;
                    }
                }
            }
            if non_null_count > 0
                && all_same_scalar
                && let Some(sc) = uniform_scalar
            {
                return TxArgClassification::Flat(FlatArgShape::Scalar(sc));
            }
            TxArgClassification::NonFlatPlain
        }
        UiTypeExpr::Object { members, .. } => {
            classify_record_members_as_flat(prog, mod_id, members, subst)
        }
        UiTypeExpr::Ref { name, args, .. } => {
            if args.is_empty()
                && let Some((amod, aty)) = subst.get(name)
            {
                return classify_tx_arg_type(prog, *amod, aty, &BTreeMap::new());
            }
            if matches!(
                name.as_str(),
                "Function"
                    | "Map"
                    | "Set"
                    | "WeakMap"
                    | "WeakSet"
                    | "Date"
                    | "RegExp"
                    | "Promise"
                    | "Error"
            ) {
                return TxArgClassification::NotPlainData(format!("`{name}`"));
            }
            if prog.modules[mod_id]
                .tree
                .ui_meta
                .classes
                .iter()
                .any(|(cn, _, _)| cn == name)
            {
                return TxArgClassification::NotPlainData(format!("class `{name}`"));
            }
            if matches!(
                name.as_str(),
                "Shared" | "Json" | "Array" | "ReadonlyArray" | "Record"
            ) {
                for a in args {
                    if let TxArgClassification::NotPlainData(why) =
                        classify_tx_arg_type(prog, mod_id, a, subst)
                    {
                        return TxArgClassification::NotPlainData(why);
                    }
                }
                return TxArgClassification::NonFlatPlain;
            }
            if name == "Result" && !args.is_empty() {
                let ok_cls = classify_tx_arg_type(prog, mod_id, &args[0], subst);
                let err_cls = args
                    .get(1)
                    .map(|e| classify_tx_arg_type(prog, mod_id, e, subst))
                    .unwrap_or(TxArgClassification::Flat(FlatArgShape::Scalar(
                        FlatScalarKind::String,
                    )));
                match (ok_cls, err_cls) {
                    (TxArgClassification::NotPlainData(w), _)
                    | (_, TxArgClassification::NotPlainData(w)) => {
                        return TxArgClassification::NotPlainData(w);
                    }
                    (
                        TxArgClassification::Flat(ok_shape),
                        TxArgClassification::Flat(FlatArgShape::Scalar(err_sc)),
                    ) => {
                        let ok_fields = match ok_shape {
                            FlatArgShape::Scalar(sc) => vec![("value".to_owned(), sc)],
                            FlatArgShape::FlatRecord(fs) => fs,
                            FlatArgShape::ResultRecord { .. } => {
                                return TxArgClassification::NonFlatPlain;
                            }
                        };
                        return TxArgClassification::Flat(FlatArgShape::ResultRecord {
                            ok_fields,
                            err_scalar: err_sc,
                        });
                    }
                    _ => return TxArgClassification::NonFlatPlain,
                }
            }
            if let Some(resolved) = prog.resolve_type_name(mod_id, name) {
                match resolved {
                    ResolvedTypeRef::Enum(emod, eidx) => {
                        let is_str = prog.modules[emod].tree.ui_meta.enums[eidx]
                            .members
                            .iter()
                            .any(|(_, v)| {
                                matches!(
                                    v,
                                    crate::engine::compiler::ui::front_end::UiEnumMemberVal::String(
                                        _
                                    )
                                )
                            });
                        return TxArgClassification::Flat(FlatArgShape::Scalar(if is_str {
                            FlatScalarKind::String
                        } else {
                            FlatScalarKind::Number
                        }));
                    }
                    ResolvedTypeRef::TypeAlias(amod, aidx) => {
                        let a = &prog.modules[amod].tree.ui_meta.type_aliases[aidx];
                        let csubst = bind_type_params(&a.type_params, args, mod_id, subst, amod);
                        return classify_tx_arg_type(prog, amod, &a.ty, &csubst);
                    }
                    ResolvedTypeRef::Interface(imod, iidx) => {
                        let iface = &prog.modules[imod].tree.ui_meta.interfaces[iidx];
                        let csubst =
                            bind_type_params(&iface.type_params, args, mod_id, subst, imod);
                        return classify_record_members_as_flat(
                            prog,
                            imod,
                            &iface.members,
                            &csubst,
                        );
                    }
                    ResolvedTypeRef::Namespace(_) => {}
                }
            }
            TxArgClassification::NonFlatPlain
        }
        _ => TxArgClassification::NonFlatPlain,
    }
}

fn classify_record_members_as_flat(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    members: &[UiObjectMember],
    subst: &BTreeMap<String, (ModuleId, UiTypeExpr)>,
) -> TxArgClassification {
    let mut flat_fields = Vec::new();
    for m in members {
        match m {
            UiObjectMember::Property {
                name, ty, optional, ..
            } => {
                if *optional {
                    return TxArgClassification::NonFlatPlain;
                }
                match classify_tx_arg_type(prog, mod_id, ty, subst) {
                    TxArgClassification::Flat(FlatArgShape::Scalar(sc)) => {
                        flat_fields.push((name.clone(), sc));
                    }
                    TxArgClassification::NotPlainData(why) => {
                        return TxArgClassification::NotPlainData(why);
                    }
                    _ => return TxArgClassification::NonFlatPlain,
                }
            }
            UiObjectMember::NonPlain { desc, .. } => {
                return TxArgClassification::NotPlainData(desc.clone());
            }
            _ => return TxArgClassification::NonFlatPlain,
        }
    }
    if flat_fields.is_empty() {
        TxArgClassification::NonFlatPlain
    } else {
        TxArgClassification::Flat(FlatArgShape::FlatRecord(flat_fields))
    }
}

// ============================================================================
// `C5` `PackedStruct` Object Literal Key Reordering & `ts_param_hints` Attachment
// ============================================================================

fn annotate_and_reorder_program_ir(prog: &mut LinkedProgram, layout: &ModelLayout) {
    // 1. Build unique exact key-set -> canonical field order map from `layout.structs`
    let mut keyset_to_order: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    let mut ambiguous: BTreeSet<Vec<String>> = BTreeSet::new();
    for s in &layout.structs {
        if s.fields.len() < 2 || s.fields.len() > 64 {
            continue;
        }
        let order: Vec<String> = s.fields.iter().map(|f| f.name.clone()).collect();
        let mut sorted = order.clone();
        sorted.sort();
        if let Some(prev) = keyset_to_order.get(&sorted) {
            if *prev != order {
                ambiguous.insert(sorted);
            }
        } else {
            keyset_to_order.insert(sorted, order);
        }
    }
    for amb in &ambiguous {
        keyset_to_order.remove(amb);
    }

    // 2. Attach `ts_param_hints` and `ts_return_hint` on module functions using `layout`!
    let mod_count = prog.modules.len();
    for mod_id in 0..mod_count {
        let param_annots = prog.modules[mod_id].tree.ui_meta.param_types.clone();
        let ret_annots = prog.modules[mod_id].tree.ui_meta.return_types.clone();

        for (fid, pidx, texpr) in param_annots {
            if usize::from(pidx) < 8
                && let Some(mty) = resolve_type_for_hint(prog, layout, mod_id, &texpr)
            {
                let hint = layout.ts_hint_for(&mty);
                if hint != TsTypeHint::Unknown {
                    let f = &mut prog.modules[mod_id].tree.functions[fid];
                    while f.ts_param_hints.len() <= usize::from(pidx) {
                        f.ts_param_hints.push(TsTypeHint::Unknown);
                    }
                    f.ts_param_hints[usize::from(pidx)] = hint;
                }
            }
        }
        for (fid, texpr) in ret_annots {
            if let Some(mty) = resolve_type_for_hint(prog, layout, mod_id, &texpr) {
                let hint = layout.ts_hint_for(&mty);
                if hint != TsTypeHint::Unknown {
                    prog.modules[mod_id].tree.functions[fid].ts_return_hint = hint;
                }
            }
        }

        // 3. Promote unmutated, uncaptured simple parameters in default-arg functions back to `GetArg(i)`
        //    and reorder out-of-order pure object literals in `App` modules (`C5`)!
        if prog.modules[mod_id].role == crate::engine::compiler::ui::module_graph::ModuleRole::App {
            promote_readonly_default_env_params_in_tree(&mut prog.modules[mod_id].tree);
            if !keyset_to_order.is_empty() {
                for fn_idx in 0..prog.modules[mod_id].tree.functions.len() {
                    reorder_object_literals_in_fn(
                        &mut prog.modules[mod_id].tree.functions[fn_idx],
                        &keyset_to_order,
                    );
                }
            }
        }
    }
}

fn promote_readonly_default_env_params_in_tree(
    tree: &mut crate::engine::compiler::FunctionTree<'_>,
) {
    use crate::engine::code::bytecode::Instruction;
    use crate::engine::code::function::metadata::ClosureSource;
    use crate::engine::compiler::model::ir::IrOp;

    let fn_count = tree.functions.len();
    for fn_idx in 0..fn_count {
        let Some(pe_idx) = tree.functions[fn_idx]
            .ops
            .iter()
            .position(|s| matches!(s.op, IrOp::ParameterInitializationEnd))
        else {
            continue;
        };
        if pe_idx == 0 {
            continue;
        }

        let mut captured_locals = BTreeSet::new();
        let mut captured_args = BTreeSet::new();
        for (cid, cf) in tree.functions.iter().enumerate() {
            if cid != fn_idx && cf.parent.map(|p| p.function) == Some(fn_idx) {
                for cv in &cf.closure_variables {
                    match cv.source {
                        ClosureSource::ParentLocal(l) => {
                            captured_locals.insert(l);
                        }
                        ClosureSource::ParentArgument(a) => {
                            captured_args.insert(a);
                        }
                        _ => {}
                    }
                }
            }
        }

        let ops = &mut tree.functions[fn_idx].ops;
        let count_local_writes = |ops: &[crate::engine::compiler::model::ir::SpannedIrOp],
                                  l: u16| {
            ops.iter()
                .filter(|s| {
                    matches!(
                        s.op,
                        IrOp::Bytecode(
                            Instruction::InitializeLocal(x)
                                | Instruction::PutLocal(x)
                                | Instruction::PutLocalCheck(x)
                                | Instruction::SetLocal(x)
                                | Instruction::SetLocalCheck(x)
                        ) if x == l
                    )
                })
                .count()
        };
        let count_local_reads = |ops: &[crate::engine::compiler::model::ir::SpannedIrOp],
                                 l: u16| {
            ops.iter()
                .filter(|s| {
                    matches!(
                        s.op,
                        IrOp::Bytecode(Instruction::GetLocal(x) | Instruction::GetLocalCheck(x))
                            if x == l
                    )
                })
                .count()
        };
        let count_arg_refs = |ops: &[crate::engine::compiler::model::ir::SpannedIrOp], a: u16| {
            ops.iter()
                .filter(|s| {
                    matches!(
                        s.op,
                        IrOp::Bytecode(
                            Instruction::GetArg(x)
                                | Instruction::PutArg(x)
                                | Instruction::SetArg(x)
                        ) if x == a
                    )
                })
                .count()
        };

        let has_arg_writes = |ops: &[crate::engine::compiler::model::ir::SpannedIrOp], a: u16| {
            ops.iter().any(|s| {
                matches!(
                    s.op,
                    IrOp::Bytecode(Instruction::PutArg(x) | Instruction::SetArg(x)) if x == a
                )
            })
        };

        type ParamCandidate = (usize, u16, u16, Option<(usize, u16)>);
        let mut candidates: Vec<ParamCandidate> = Vec::new();
        let mut p = 0usize;
        while p + 1 < pe_idx {
            if let (
                &IrOp::Bytecode(Instruction::GetArg(pidx)),
                &IrOp::Bytecode(Instruction::InitializeLocal(param_loc)),
            ) = (&ops[p].op, &ops[p + 1].op)
            {
                if pidx < 8
                    && !captured_args.contains(&pidx)
                    && !captured_locals.contains(&param_loc)
                    && !has_arg_writes(ops, pidx)
                    && count_arg_refs(&ops[..pe_idx], pidx) == 1
                    && count_local_writes(ops, param_loc) == 1
                {
                    let mut body_copy = None;
                    for q in (p + 2)..pe_idx.saturating_sub(1) {
                        if matches!(
                            ops[q].op,
                            IrOp::Bytecode(
                                Instruction::GetLocalCheck(x) | Instruction::GetLocal(x)
                            ) if x == param_loc
                        ) && let IrOp::Bytecode(
                            Instruction::PutLocal(bloc) | Instruction::InitializeLocal(bloc),
                        ) = ops[q + 1].op
                        {
                            body_copy = Some((q, bloc));
                            break;
                        }
                    }
                    if let Some((q, body_loc)) = body_copy {
                        if !captured_locals.contains(&body_loc)
                            && count_local_reads(ops, param_loc) == 1
                            && count_local_writes(ops, body_loc) == 1
                        {
                            candidates.push((p, pidx, param_loc, Some((q, body_loc))));
                        }
                    } else {
                        candidates.push((p, pidx, param_loc, None));
                    }
                }
                p += 2;
                continue;
            }
            p += 1;
        }

        for (init_p, pidx, param_loc, body_copy) in candidates {
            ops[init_p].op = IrOp::Bytecode(Instruction::Undefined);
            let target_loc = if let Some((copy_q, body_loc)) = body_copy {
                ops[copy_q].op = IrOp::Bytecode(Instruction::Undefined);
                body_loc
            } else {
                param_loc
            };
            for sop in &mut ops[(pe_idx + 1)..] {
                if matches!(
                    sop.op,
                    IrOp::Bytecode(Instruction::GetLocal(x) | Instruction::GetLocalCheck(x))
                        if x == target_loc
                ) {
                    sop.op = IrOp::Bytecode(Instruction::GetArg(pidx));
                }
            }
        }
    }
}

pub(crate) fn resolve_type_for_hint(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    texpr: &UiTypeExpr,
) -> Option<ModelType> {
    let (t, _) = unwrap_focus_or_draft(texpr);
    match t {
        UiTypeExpr::Number(_) | UiTypeExpr::NumberLit(_, _) => Some(ModelType::Number),
        UiTypeExpr::Boolean(_) | UiTypeExpr::BoolLit(_, _) => Some(ModelType::Boolean),
        UiTypeExpr::String(_) | UiTypeExpr::StringLit(_, _) => Some(ModelType::String),
        UiTypeExpr::Array { elem, .. } => {
            let inner = resolve_type_for_hint(prog, layout, mod_id, elem)?;
            Some(ModelType::Array(Box::new(inner)))
        }
        UiTypeExpr::Ref { name, args, .. } => {
            if matches!(name.as_str(), "Shared" | "Json") {
                return Some(ModelType::Shared);
            }
            if matches!(name.as_str(), "Array" | "ReadonlyArray") && args.len() == 1 {
                let inner = resolve_type_for_hint(prog, layout, mod_id, &args[0])?;
                return Some(ModelType::Array(Box::new(inner)));
            }
            if let Some(ResolvedTypeRef::Interface(imod, iidx)) =
                prog.resolve_type_name(mod_id, name)
            {
                let iname = &prog.modules[imod].tree.ui_meta.interfaces[iidx].name;
                return layout
                    .structs
                    .iter()
                    .find(|s| s.original_name == *iname)
                    .map(|s| ModelType::Struct(s.id));
            }
            if let Some(ResolvedTypeRef::TypeAlias(amod, aidx)) =
                prog.resolve_type_name(mod_id, name)
            {
                let aty = &prog.modules[amod].tree.ui_meta.type_aliases[aidx].ty;
                return resolve_type_for_hint(prog, layout, amod, aty);
            }
            None
        }
        _ => None,
    }
}

/// Reorder pure `Instruction::Object; (<expr_i>; Instruction::DefineField(k_i))+` literals
/// in `func.ops` when `{k_0, ..., k_{m-1}}` matches a `ModelStruct` schema out of order (`C5`).
/// When any `<expr_i>` has potential side effects / calls, stores evaluated values into temporary
/// locals in **authored evaluation order** first, then defines fields in **canonical schema order**,
/// preserving 100% of JS left-to-right property evaluation semantics!
fn reorder_object_literals_in_fn(
    func: &mut FunctionIr,
    keyset_to_order: &BTreeMap<Vec<String>, Vec<String>>,
) {
    let mut cursor = 0usize;
    while cursor < func.ops.len() {
        if !matches!(func.ops[cursor].op, IrOp::Bytecode(Instruction::Object)) {
            cursor += 1;
            continue;
        }

        // Scan balanced property definitions `[cursor + 1 .. lit_end]` at relative depth `1 -> 2 -> DefineField -> 1`
        let mut fields: Vec<(String, u32, std::ops::Range<usize>)> = Vec::new();
        let mut depth: isize = 1;
        let mut prop_start = cursor + 1;
        let mut valid = true;
        let mut idx = cursor + 1;
        let mut lit_end = cursor + 1;

        while idx < func.ops.len() {
            if depth == 2
                && let IrOp::Bytecode(Instruction::DefineField(key_c)) = func.ops[idx].op
            {
                let Some(kname) = ir_const_string(func, key_c) else {
                    valid = false;
                    break;
                };
                // Confine jumps strictly inside `prop_start..idx`
                let jumps_ok = (prop_start..idx).all(|p| match func.ops[p].op {
                    IrOp::Bytecode(ref insn) => {
                        let mut copy = insn.clone();
                        instruction_jump_target_mut(&mut copy)
                            .is_none_or(|t| (*t as usize) >= prop_start && (*t as usize) <= idx)
                    }
                    _ => true,
                });
                if !jumps_ok {
                    valid = false;
                    break;
                }
                fields.push((kname, key_c, prop_start..idx));
                depth = 1;
                prop_start = idx + 1;
                lit_end = idx + 1;
                idx += 1;
                continue;
            }
            if depth == 1 && idx == prop_start {
                // Check if the object literal has finished (next instruction consumes the object or doesn't belong to DefineField)
                let (popped, _) = func.ops[idx].op.stack_effect();
                if popped >= 1
                    || matches!(
                        func.ops[idx].op,
                        IrOp::Bytecode(
                            Instruction::Return
                                | Instruction::Goto(_)
                                | Instruction::IfFalse(_)
                                | Instruction::IfTrue(_)
                        ) | IrOp::LeaveScope(_)
                    )
                {
                    break;
                }
            }
            if matches!(
                func.ops[idx].op,
                IrOp::Bytecode(
                    Instruction::CopyDataProperties
                        | Instruction::DefineFieldComputed
                        | Instruction::DefineMethod { .. }
                        | Instruction::DefineMethodComputed { .. }
                        | Instruction::SetProto
                )
            ) && depth <= 2
            {
                valid = false;
                break;
            }
            let (popped, pushed) = func.ops[idx].op.stack_effect();
            let next_depth = (depth - popped as isize) + pushed as isize;
            if next_depth < 1 {
                break;
            }
            depth = next_depth;
            idx += 1;
        }

        if !valid || fields.len() < 2 || lit_end != prop_start {
            cursor += 1;
            continue;
        }

        let current_keys: Vec<String> = fields.iter().map(|(k, _, _)| k.clone()).collect();
        let mut sorted_keys = current_keys.clone();
        sorted_keys.sort();
        sorted_keys.dedup();
        if sorted_keys.len() != fields.len() {
            cursor += 1;
            continue;
        }
        let Some(canonical_order) = keyset_to_order.get(&sorted_keys) else {
            cursor += 1;
            continue;
        };
        if current_keys == *canonical_order {
            cursor += 1;
            continue;
        }

        // Check if every property expression is pure (no calls/mutations) so we can reorder slices directly;
        // otherwise evaluate in authored order into scratch locals first!
        let all_pure = fields.iter().all(|(_, _, r)| {
            func.ops[r.clone()].iter().all(|sop| {
                !matches!(
                    sop.op,
                    IrOp::Bytecode(
                        Instruction::Call(_)
                            | Instruction::CallMethod(_)
                            | Instruction::PutLocal(_)
                            | Instruction::SetLocal(_)
                            | Instruction::PutArg(_)
                            | Instruction::SetArg(_)
                            | Instruction::PutField(_)
                            | Instruction::PutArrayEl
                    )
                )
            })
        });

        let mut replacement: Vec<SpannedIrOp> = Vec::new();
        if all_pure {
            replacement.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Object),
                pc_site: func.ops[cursor].pc_site,
            });
            for target_key in canonical_order {
                let (_, key_c, range) = fields
                    .iter()
                    .find(|(k, _, _)| k == target_key)
                    .expect("canonical key present");
                let dst_start = replacement.len();
                for p in range.clone() {
                    let mut op_copy = clone_spanned_ir_op(&func.ops[p]);
                    if let IrOp::Bytecode(ref mut insn) = op_copy.op
                        && let Some(t) = instruction_jump_target_mut(insn)
                    {
                        let old_t = *t as usize;
                        if old_t >= range.start && old_t <= range.end {
                            *t = (dst_start + (old_t - range.start)) as u32;
                        }
                    }
                    replacement.push(op_copy);
                }
                replacement.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::DefineField(*key_c)),
                    pc_site: None,
                });
            }
            if ForwardIrBuilder::replace_range_once(func, cursor..lit_end, replacement, false)
                .is_ok()
            {
                cursor += 1;
                continue;
            }
        }
        cursor += 1;
    }
}

// ============================================================================
// Pure-Borrowing Schema Codecs via `StackFnBuilder` (`encode`, `clone`, `decode`)
// ============================================================================

#[derive(Clone, Debug, Default)]
pub struct SynthesizedCodecs {
    /// `ModelType` -> `bundle_fn` local slot holding `__pui_encode_<slug>(v): string` (`TreeBorrow`).
    pub encode_locals: BTreeMap<ModelType, (String, u16)>,
    /// `ModelType` -> `bundle_fn` local slot holding `__pui_clone_<slug>(v): T` (`TreeBorrow`).
    pub clone_locals: BTreeMap<ModelType, (String, u16)>,
    /// `ModelType` -> `bundle_fn` local slot holding `__pui_decode_val_<slug>(parsed): T`.
    pub decode_val_locals: BTreeMap<ModelType, (String, u16)>,
    /// `ModelType` -> `bundle_fn` local slot holding `__pui_decode_text_<slug>(json): T`.
    pub decode_text_locals: BTreeMap<ModelType, (String, u16)>,
    /// Pure-borrowing function names registered for `PUI801` `TreeBorrow` verification!
    pub borrow_fn_names: Vec<String>,
}

/// Synthesize pure-borrowing `encode` & `clone` and `PackedStruct`-constructing `decode`
/// `UnlinkedFunction`s directly into `linker.bundle` for every reachable `ModelType`!
pub fn synthesize_model_codecs(
    layout: &ModelLayout,
    linker: &mut ModuleIrLinker,
    deep_freeze_bundle_local: Option<u16>,
    encode_plain_bundle_local: Option<u16>,
) -> Result<(SynthesizedCodecs, Vec<(u16, u32)>), String> {
    // Post-order DFS (children before parents) so every child `encode` / `clone` / `decode_val`
    // `UnlinkedFunction` precedes any parent codec that calls it in `linker.bundle.constants`
    // (`perceus.rs` `borrow_callee_closures` single-pass bottom-up contract)!
    let mut visited = BTreeSet::new();
    let mut all_types = Vec::new();
    for t in &layout.codec_types {
        collect_all_nested_codec_types_postorder(t, layout, &mut visited, &mut all_types);
    }
    let mut out = SynthesizedCodecs::default();
    for (cid, ty) in all_types.iter().enumerate() {
        if matches!(
            ty,
            ModelType::Number
                | ModelType::Struct(_)
                | ModelType::Array(_)
                | ModelType::DiscriminatedUnion { .. }
                | ModelType::Nullable(_)
        ) {
            let enc_name = format!("$E{cid}");
            let enc_loc = linker
                .bundle
                .alloc_local(None, false, false, TsTypeHint::Unknown)?;
            out.encode_locals
                .insert(ty.clone(), (enc_name.clone(), enc_loc));

            if !matches!(ty, ModelType::Number) {
                let cln_name = format!("$C{cid}");
                let cln_loc = linker
                    .bundle
                    .alloc_local(None, false, false, TsTypeHint::Unknown)?;
                out.clone_locals
                    .insert(ty.clone(), (cln_name.clone(), cln_loc));

                if ty.is_linear_heap() {
                    out.borrow_fn_names.push(enc_name);
                    out.borrow_fn_names.push(cln_name);
                }
            }
        }
        let dec_v_name = format!("$V{cid}");
        let dec_v_loc = linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        out.decode_val_locals
            .insert(ty.clone(), (dec_v_name, dec_v_loc));

        let dec_t_name = format!("$T{cid}");
        let dec_t_loc = linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        out.decode_text_locals
            .insert(ty.clone(), (dec_t_name, dec_t_loc));
    }

    let json_global_cv = linker.ensure_global("JSON")?;
    let array_global_cv = linker.ensure_global("Array")?;
    let error_global_cv = linker.ensure_global("Error")?;
    let shared_schemas = layout.shared_ts_schemas();

    let mut inits: Vec<(u16, u32)> = Vec::new();

    for ty in &all_types {
        if let Some((enc_name, enc_loc)) = out.encode_locals.get(ty).cloned() {
            let fn_unlinked = build_encode_fn(
                ty,
                &enc_name,
                layout,
                &out,
                json_global_cv,
                encode_plain_bundle_local,
                shared_schemas.clone(),
            )?;
            let c_idx = linker.bundle.add_child(fn_unlinked)?;
            inits.push((enc_loc, c_idx));
        }
        if let Some((cln_name, cln_loc)) = out.clone_locals.get(ty).cloned() {
            let fn_unlinked = build_clone_fn(ty, &cln_name, layout, &out, shared_schemas.clone())?;
            let c_idx = linker.bundle.add_child(fn_unlinked)?;
            inits.push((cln_loc, c_idx));
        }
        if let Some((dec_v_name, dec_v_loc)) = out.decode_val_locals.get(ty).cloned() {
            let fn_unlinked = build_decode_val_fn(
                ty,
                &dec_v_name,
                layout,
                &out,
                array_global_cv,
                error_global_cv,
                deep_freeze_bundle_local,
                shared_schemas.clone(),
            )?;
            let c_idx = linker.bundle.add_child(fn_unlinked)?;
            inits.push((dec_v_loc, c_idx));

            let (dec_t_name, dec_t_loc) = out.decode_text_locals[ty].clone();
            let mut dt = StackFnBuilder::new(Some(&dec_t_name));
            dt.add_param("text", TsTypeHint::Primitive)?;
            dt.set_return_hint(layout.ts_hint_for(ty));
            let dv_cv = dt.capture_parent_local(dec_v_loc, &dec_v_name, false, false)?;
            let j_cv = dt.capture_parent_global(json_global_cv, "JSON")?;
            dt.emit(Instruction::GetVarRef(dv_cv));
            dt.emit(Instruction::GetVar(j_cv));
            dt.get_field2("parse")?;
            dt.emit(Instruction::GetArg(0));
            dt.emit(Instruction::CallMethod(1));
            dt.emit(Instruction::Call(1));
            dt.emit(Instruction::Return);
            let dt_unlinked = dt.finish("__pui_codecs.ts", shared_schemas.clone())?;
            let dt_c = linker.bundle.add_child(dt_unlinked)?;
            inits.push((dec_t_loc, dt_c));
        }
    }

    Ok((out, inits))
}

fn collect_all_nested_codec_types_postorder(
    ty: &ModelType,
    layout: &ModelLayout,
    visited: &mut BTreeSet<ModelType>,
    out: &mut Vec<ModelType>,
) {
    if !visited.insert(ty.clone()) {
        return;
    }
    match ty {
        ModelType::Struct(sid) => {
            for f in &layout.structs[*sid].fields {
                collect_all_nested_codec_types_postorder(&f.ty, layout, visited, out);
            }
        }
        ModelType::Array(elem) => {
            collect_all_nested_codec_types_postorder(elem, layout, visited, out);
        }
        ModelType::Nullable(inner) => {
            collect_all_nested_codec_types_postorder(inner, layout, visited, out);
        }
        ModelType::DiscriminatedUnion { variants, .. } => {
            for (_, sid) in variants {
                collect_all_nested_codec_types_postorder(
                    &ModelType::Struct(*sid),
                    layout,
                    visited,
                    out,
                );
            }
        }
        _ => {}
    }
    out.push(ty.clone());
}

fn emit_encode_value_expr(
    b: &mut StackFnBuilder,
    ty: &ModelType,
    emit_val: impl FnOnce(&mut StackFnBuilder) -> Result<(), String>,
    codecs: &SynthesizedCodecs,
    json_parent_gcv: u16,
    encode_plain_bundle_local: Option<u16>,
) -> Result<(), String> {
    match ty {
        ModelType::Boolean => {
            b.push_str("")?;
            emit_val(b)?;
            b.emit(Instruction::Add);
        }
        ModelType::String | ModelType::StringEnum(_) => {
            let j_cv = b.capture_parent_global(json_parent_gcv, "JSON")?;
            b.emit(Instruction::GetVar(j_cv));
            b.get_field2("stringify")?;
            emit_val(b)?;
            b.emit(Instruction::CallMethod(1));
        }
        ModelType::Shared | ModelType::PermissivePlain => {
            if let Some(ep_loc) = encode_plain_bundle_local {
                let ep_cv = b.capture_parent_local(ep_loc, "encode", false, false)?;
                b.emit(Instruction::GetVarRef(ep_cv));
                emit_val(b)?;
                b.emit(Instruction::Call(1));
            } else {
                let j_cv = b.capture_parent_global(json_parent_gcv, "JSON")?;
                b.emit(Instruction::GetVar(j_cv));
                b.get_field2("stringify")?;
                emit_val(b)?;
                b.emit(Instruction::CallMethod(1));
            }
        }
        other => {
            let (fn_name, loc) = &codecs.encode_locals[other];
            let cv = b.capture_parent_local(*loc, fn_name, false, false)?;
            b.emit(Instruction::GetVarRef(cv));
            emit_val(b)?;
            b.emit(Instruction::Call(1));
        }
    }
    Ok(())
}

fn build_encode_fn(
    ty: &ModelType,
    fn_name: &str,
    layout: &ModelLayout,
    codecs: &SynthesizedCodecs,
    json_parent_gcv: u16,
    encode_plain_bundle_local: Option<u16>,
    schemas: Option<Rc<[TsStructSchema]>>,
) -> Result<UnlinkedFunction, String> {
    let mut b = StackFnBuilder::new(Some(fn_name));
    b.add_param("v", layout.ts_hint_for(ty))?;
    b.set_return_hint(TsTypeHint::Primitive);

    match ty {
        ModelType::Number => {
            // Non-finite numbers (`NaN`, `Infinity`, `-Infinity`) encode as `"null"` to match
            // `JSON.stringify` / Reference `encodeValue`; `(v - v) === 0` is true iff finite.
            let non_finite_lbl = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Sub);
            b.push_i32(0);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, non_finite_lbl);
            b.push_str("")?;
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Add);
            b.emit(Instruction::Return);
            b.bind_label(non_finite_lbl)?;
            b.push_str("null")?;
            b.emit(Instruction::Return);
        }
        ModelType::Struct(sid) => {
            let fields = &layout.structs[*sid].fields;
            if fields.is_empty() {
                b.push_str("{}")?;
                b.emit(Instruction::Return);
            } else {
                // Canonical deterministic JSON key ordering (lexicographic by field name,
                // matching `packages/perceus-ui/src/kernel/codecs.ts` `encode()`)!
                let mut sorted_fields: Vec<_> = fields.iter().collect();
                sorted_fields.sort_by(|a, b| a.name.cmp(&b.name));
                for (i, f) in sorted_fields.into_iter().enumerate() {
                    let prefix = if i == 0 {
                        format!("{{\"{}\":", f.name)
                    } else {
                        format!(",\"{}\":", f.name)
                    };
                    b.push_str(&prefix)?;
                    if i > 0 {
                        b.emit(Instruction::Add);
                    }
                    let fname = f.name.clone();
                    emit_encode_value_expr(
                        &mut b,
                        &f.ty,
                        |b2| {
                            b2.emit(Instruction::GetArg(0));
                            b2.get_field(&fname)
                        },
                        codecs,
                        json_parent_gcv,
                        encode_plain_bundle_local,
                    )?;
                    b.emit(Instruction::Add);
                }
                b.push_str("}")?;
                b.emit(Instruction::Add);
                b.emit(Instruction::Return);
            }
        }
        ModelType::Array(elem) => {
            let out_loc = b.alloc_local(Some("s"), false, false, TsTypeHint::Primitive)?;
            let idx_loc = b.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
            let len_loc = b.alloc_local(Some("n"), false, false, TsTypeHint::Number)?;
            b.push_str("[")?;
            b.emit(Instruction::PutLocal(out_loc));
            b.push_i32(0);
            b.emit(Instruction::PutLocal(idx_loc));
            b.emit(Instruction::GetArg(0));
            b.get_field("length")?;
            b.emit(Instruction::PutLocal(len_loc));

            let loop_top = b.new_label();
            let loop_end = b.new_label();
            b.bind_label(loop_top)?;
            b.emit(Instruction::GetLocal(idx_loc));
            b.emit(Instruction::GetLocal(len_loc));
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfFalse, loop_end);

            let no_comma = b.new_label();
            b.emit(Instruction::GetLocal(idx_loc));
            b.push_i32(0);
            b.emit(Instruction::Gt);
            b.emit_jump(JumpOp::IfFalse, no_comma);
            b.emit(Instruction::GetLocal(out_loc));
            b.push_str(",")?;
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(out_loc));
            b.bind_label(no_comma)?;

            b.emit(Instruction::GetLocal(out_loc));
            emit_encode_value_expr(
                &mut b,
                elem,
                |b2| {
                    b2.emit(Instruction::GetArg(0));
                    b2.emit(Instruction::GetLocal(idx_loc));
                    b2.emit(Instruction::GetArrayEl);
                    Ok(())
                },
                codecs,
                json_parent_gcv,
                encode_plain_bundle_local,
            )?;
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(out_loc));

            b.emit(Instruction::GetLocal(idx_loc));
            b.push_i32(1);
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(idx_loc));
            b.emit_jump(JumpOp::Goto, loop_top);

            b.bind_label(loop_end)?;
            b.emit(Instruction::GetLocal(out_loc));
            b.push_str("]")?;
            b.emit(Instruction::Add);
            b.emit(Instruction::Return);
        }
        ModelType::Nullable(inner) => {
            let not_null = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::IsUndefinedOrNull);
            b.emit_jump(JumpOp::IfFalse, not_null);
            b.push_str("null")?;
            b.emit(Instruction::Return);
            b.bind_label(not_null)?;
            emit_encode_value_expr(
                &mut b,
                inner,
                |b2| {
                    b2.emit(Instruction::GetArg(0));
                    Ok(())
                },
                codecs,
                json_parent_gcv,
                encode_plain_bundle_local,
            )?;
            b.emit(Instruction::Return);
        }
        ModelType::DiscriminatedUnion {
            tag_field,
            variants,
        } => {
            let tag_loc = b.alloc_local(Some("tag"), false, false, TsTypeHint::Primitive)?;
            b.emit(Instruction::GetArg(0));
            b.get_field(tag_field)?;
            b.pushes_to_string_local(tag_loc);

            for (idx, (tag_val, sid)) in variants.iter().enumerate() {
                let is_last = idx + 1 == variants.len();
                let next_arm = b.new_label();
                if !is_last {
                    b.emit(Instruction::GetLocal(tag_loc));
                    b.push_str(tag_val)?;
                    b.emit(Instruction::StrictEq);
                    b.emit_jump(JumpOp::IfFalse, next_arm);
                }
                let vty = ModelType::Struct(*sid);
                let (v_enc_name, v_enc_loc) = &codecs.encode_locals[&vty];
                let cv = b.capture_parent_local(*v_enc_loc, v_enc_name, false, false)?;
                b.emit(Instruction::GetVarRef(cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Call(1));
                b.emit(Instruction::Return);
                if !is_last {
                    b.bind_label(next_arm)?;
                }
            }
        }
        _ => {
            b.push_str("null")?;
            b.emit(Instruction::Return);
        }
    }

    b.finish("__pui_codecs.ts", schemas)
}

impl StackFnBuilder {
    fn pushes_to_string_local(&mut self, local: u16) {
        let _ = self.push_str("");
        self.emit(Instruction::Add);
        self.emit(Instruction::PutLocal(local));
    }
}

fn emit_clone_value_expr(
    b: &mut StackFnBuilder,
    ty: &ModelType,
    emit_val: impl FnOnce(&mut StackFnBuilder) -> Result<(), String>,
    codecs: &SynthesizedCodecs,
) -> Result<(), String> {
    match ty {
        ModelType::Number
        | ModelType::Boolean
        | ModelType::String
        | ModelType::StringEnum(_)
        | ModelType::Shared
        | ModelType::PermissivePlain => {
            // Scalars, strings, and `Shared<T>` islands (`rc == 255` frozen) clone in O(1) by value!
            emit_val(b)
        }
        other => {
            let (fn_name, loc) = &codecs.clone_locals[other];
            let cv = b.capture_parent_local(*loc, fn_name, false, false)?;
            b.emit(Instruction::GetVarRef(cv));
            emit_val(b)?;
            b.emit(Instruction::Call(1));
            Ok(())
        }
    }
}

fn build_clone_fn(
    ty: &ModelType,
    fn_name: &str,
    layout: &ModelLayout,
    codecs: &SynthesizedCodecs,
    schemas: Option<Rc<[TsStructSchema]>>,
) -> Result<UnlinkedFunction, String> {
    let hint = layout.ts_hint_for(ty);
    let mut b = StackFnBuilder::new(Some(fn_name));
    b.add_param("v", hint)?;
    b.set_return_hint(hint);

    match ty {
        ModelType::Struct(sid) => {
            // Emit `Object; DefineField(f0); ...` in exact `C5` schema field order -> `PackedNew`!
            b.emit(Instruction::Object);
            for f in &layout.structs[*sid].fields {
                let fname = f.name.clone();
                emit_clone_value_expr(
                    &mut b,
                    &f.ty,
                    |b2| {
                        b2.emit(Instruction::GetArg(0));
                        b2.get_field(&fname)
                    },
                    codecs,
                )?;
                b.define_field(&fname)?;
            }
            b.emit(Instruction::Return);
        }
        ModelType::Array(elem) => {
            let out_loc = b.alloc_local(Some("arr"), false, false, hint)?;
            let idx_loc = b.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
            let len_loc = b.alloc_local(Some("n"), false, false, TsTypeHint::Number)?;
            b.emit(Instruction::ArrayFrom(0));
            b.emit(Instruction::PutLocal(out_loc));
            b.push_i32(0);
            b.emit(Instruction::PutLocal(idx_loc));
            b.emit(Instruction::GetArg(0));
            b.get_field("length")?;
            b.emit(Instruction::PutLocal(len_loc));

            let top = b.new_label();
            let end = b.new_label();
            b.bind_label(top)?;
            b.emit(Instruction::GetLocal(idx_loc));
            b.emit(Instruction::GetLocal(len_loc));
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfFalse, end);

            b.emit(Instruction::GetLocal(out_loc));
            b.get_field2("push")?;
            emit_clone_value_expr(
                &mut b,
                elem,
                |b2| {
                    b2.emit(Instruction::GetArg(0));
                    b2.emit(Instruction::GetLocal(idx_loc));
                    b2.emit(Instruction::GetArrayEl);
                    Ok(())
                },
                codecs,
            )?;
            b.emit(Instruction::CallMethod(1));
            b.emit(Instruction::Drop);

            b.emit(Instruction::GetLocal(idx_loc));
            b.push_i32(1);
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(idx_loc));
            b.emit_jump(JumpOp::Goto, top);

            b.bind_label(end)?;
            b.emit(Instruction::GetLocal(out_loc));
            b.emit(Instruction::Return);
        }
        ModelType::Nullable(inner) => {
            let not_null = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::IsUndefinedOrNull);
            b.emit_jump(JumpOp::IfFalse, not_null);
            b.emit(Instruction::Null);
            b.emit(Instruction::Return);
            b.bind_label(not_null)?;
            emit_clone_value_expr(
                &mut b,
                inner,
                |b2| {
                    b2.emit(Instruction::GetArg(0));
                    Ok(())
                },
                codecs,
            )?;
            b.emit(Instruction::Return);
        }
        ModelType::DiscriminatedUnion {
            tag_field,
            variants,
        } => {
            let tag_loc = b.alloc_local(Some("tag"), false, false, TsTypeHint::Primitive)?;
            b.emit(Instruction::GetArg(0));
            b.get_field(tag_field)?;
            b.pushes_to_string_local(tag_loc);

            for (idx, (tag_val, sid)) in variants.iter().enumerate() {
                let is_last = idx + 1 == variants.len();
                let next_arm = b.new_label();
                if !is_last {
                    b.emit(Instruction::GetLocal(tag_loc));
                    b.push_str(tag_val)?;
                    b.emit(Instruction::StrictEq);
                    b.emit_jump(JumpOp::IfFalse, next_arm);
                }
                let vty = ModelType::Struct(*sid);
                let (v_cln_name, v_cln_loc) = &codecs.clone_locals[&vty];
                let cv = b.capture_parent_local(*v_cln_loc, v_cln_name, false, false)?;
                b.emit(Instruction::GetVarRef(cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Call(1));
                b.emit(Instruction::Return);
                if !is_last {
                    b.bind_label(next_arm)?;
                }
            }
        }
        _ => {
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Return);
        }
    }

    b.finish("__pui_codecs.ts", schemas)
}

fn build_decode_val_fn(
    ty: &ModelType,
    fn_name: &str,
    layout: &ModelLayout,
    codecs: &SynthesizedCodecs,
    array_parent_gcv: u16,
    error_parent_gcv: u16,
    deep_freeze_bundle_local: Option<u16>,
    schemas: Option<Rc<[TsStructSchema]>>,
) -> Result<UnlinkedFunction, String> {
    let hint = layout.ts_hint_for(ty);
    let mut b = StackFnBuilder::new(Some(fn_name));
    b.add_param("raw", TsTypeHint::Unknown)?;
    b.set_return_hint(hint);

    let emit_throw = |b: &mut StackFnBuilder, msg: &str| -> Result<(), String> {
        let err_cv = b.capture_parent_global(error_parent_gcv, "Error")?;
        b.emit(Instruction::GetVar(err_cv));
        b.push_str(msg)?;
        b.emit(Instruction::Call(1));
        b.emit(Instruction::Throw);
        Ok(())
    };

    match ty {
        ModelType::Number => {
            let ok = b.new_label();
            let not_null = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::TypeOf);
            b.push_str("number")?;
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfTrue, ok);
            // Non-finite numbers encode as JSON `null`; decode `null` back to `NaN`.
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Null);
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfFalse, not_null);
            b.push_i32(0);
            b.push_i32(0);
            b.emit(Instruction::Div);
            b.emit(Instruction::Return);
            b.bind_label(not_null)?;
            emit_throw(&mut b, "PUI106")?;
            b.bind_label(ok)?;
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Return);
        }
        ModelType::Boolean => {
            let ok = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::TypeOf);
            b.push_str("boolean")?;
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfTrue, ok);
            emit_throw(&mut b, "PUI106")?;
            b.bind_label(ok)?;
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Return);
        }
        ModelType::String | ModelType::StringEnum(_) => {
            let ok = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::TypeOf);
            b.push_str("string")?;
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfTrue, ok);
            emit_throw(&mut b, "PUI106")?;
            b.bind_label(ok)?;
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Return);
        }
        ModelType::Shared => {
            if let Some(df_loc) = deep_freeze_bundle_local {
                let df_cv = b.capture_parent_local(df_loc, "share", false, false)?;
                b.emit(Instruction::GetVarRef(df_cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Call(1));
            } else {
                b.emit(Instruction::GetArg(0));
            }
            b.emit(Instruction::Return);
        }
        ModelType::PermissivePlain => {
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Return);
        }
        ModelType::Nullable(inner) => {
            let not_null = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::IsUndefinedOrNull);
            b.emit_jump(JumpOp::IfFalse, not_null);
            b.emit(Instruction::Null);
            b.emit(Instruction::Return);
            b.bind_label(not_null)?;
            let (in_name, in_loc) = &codecs.decode_val_locals[inner];
            let cv = b.capture_parent_local(*in_loc, in_name, false, false)?;
            b.emit(Instruction::GetVarRef(cv));
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::Call(1));
            b.emit(Instruction::Return);
        }
        ModelType::Struct(sid) => {
            let not_null = b.new_label();
            let bad = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::IsUndefinedOrNull);
            b.emit_jump(JumpOp::IfTrue, bad);
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::TypeOf);
            b.push_str("object")?;
            b.emit(Instruction::StrictEq);
            b.emit_jump(JumpOp::IfTrue, not_null);
            b.bind_label(bad)?;
            emit_throw(&mut b, "PUI106")?;
            b.bind_label(not_null)?;

            for f in &layout.structs[*sid].fields {
                let prim_typeof = match f.ty {
                    ModelType::Boolean => Some("boolean"),
                    ModelType::String | ModelType::StringEnum(_) => Some("string"),
                    _ => None,
                };
                if let Some(expected_ty) = prim_typeof {
                    b.emit(Instruction::GetArg(0));
                    b.get_field(&f.name)?;
                    b.emit(Instruction::TypeOf);
                    b.push_str(expected_ty)?;
                    b.emit(Instruction::StrictNeq);
                    b.emit_jump(JumpOp::IfTrue, bad);
                }
            }

            // Build `PackedStruct` in exact `C5` schema field order (`Object; DefineField(f0)...`)!
            b.emit(Instruction::Object);
            for f in &layout.structs[*sid].fields {
                if matches!(
                    f.ty,
                    ModelType::Boolean | ModelType::String | ModelType::StringEnum(_)
                ) {
                    b.emit(Instruction::GetArg(0));
                    b.get_field(&f.name)?;
                    b.define_field(&f.name)?;
                } else {
                    let (f_dec_name, f_dec_loc) = &codecs.decode_val_locals[&f.ty];
                    let cv = b.capture_parent_local(*f_dec_loc, f_dec_name, false, false)?;
                    b.emit(Instruction::GetVarRef(cv));
                    b.emit(Instruction::GetArg(0));
                    b.get_field(&f.name)?;
                    b.emit(Instruction::Call(1));
                    b.define_field(&f.name)?;
                }
            }
            b.emit(Instruction::Return);
        }
        ModelType::Array(elem) => {
            let ok = b.new_label();
            let arr_g = b.capture_parent_global(array_parent_gcv, "Array")?;
            b.emit(Instruction::GetVar(arr_g));
            b.get_field2("isArray")?;
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::CallMethod(1));
            b.emit_jump(JumpOp::IfTrue, ok);
            emit_throw(&mut b, "PUI106")?;
            b.bind_label(ok)?;

            let out_loc = b.alloc_local(Some("arr"), false, false, hint)?;
            let idx_loc = b.alloc_local(Some("i"), false, false, TsTypeHint::Number)?;
            let len_loc = b.alloc_local(Some("n"), false, false, TsTypeHint::Number)?;
            b.emit(Instruction::ArrayFrom(0));
            b.emit(Instruction::PutLocal(out_loc));
            b.push_i32(0);
            b.emit(Instruction::PutLocal(idx_loc));
            b.emit(Instruction::GetArg(0));
            b.get_field("length")?;
            b.emit(Instruction::PutLocal(len_loc));

            let (el_dec_name, el_dec_loc) = &codecs.decode_val_locals[elem];
            let el_cv = b.capture_parent_local(*el_dec_loc, el_dec_name, false, false)?;

            let top = b.new_label();
            let end = b.new_label();
            b.bind_label(top)?;
            b.emit(Instruction::GetLocal(idx_loc));
            b.emit(Instruction::GetLocal(len_loc));
            b.emit(Instruction::Lt);
            b.emit_jump(JumpOp::IfFalse, end);

            b.emit(Instruction::GetLocal(out_loc));
            b.get_field2("push")?;
            b.emit(Instruction::GetVarRef(el_cv));
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::GetLocal(idx_loc));
            b.emit(Instruction::GetArrayEl);
            b.emit(Instruction::Call(1));
            b.emit(Instruction::CallMethod(1));
            b.emit(Instruction::Drop);

            b.emit(Instruction::GetLocal(idx_loc));
            b.push_i32(1);
            b.emit(Instruction::Add);
            b.emit(Instruction::PutLocal(idx_loc));
            b.emit_jump(JumpOp::Goto, top);

            b.bind_label(end)?;
            b.emit(Instruction::GetLocal(out_loc));
            b.emit(Instruction::Return);
        }
        ModelType::DiscriminatedUnion {
            tag_field,
            variants,
        } => {
            let not_null = b.new_label();
            b.emit(Instruction::GetArg(0));
            b.emit(Instruction::IsUndefinedOrNull);
            b.emit_jump(JumpOp::IfFalse, not_null);
            emit_throw(&mut b, "PUI106: decode expected discriminated union object")?;
            b.bind_label(not_null)?;

            let tag_loc = b.alloc_local(Some("tag"), false, false, TsTypeHint::Primitive)?;
            b.emit(Instruction::GetArg(0));
            b.get_field(tag_field)?;
            b.pushes_to_string_local(tag_loc);

            for (tag_val, sid) in variants {
                let next_arm = b.new_label();
                b.emit(Instruction::GetLocal(tag_loc));
                b.push_str(tag_val)?;
                b.emit(Instruction::StrictEq);
                b.emit_jump(JumpOp::IfFalse, next_arm);

                let vty = ModelType::Struct(*sid);
                let (v_dec_name, v_dec_loc) = &codecs.decode_val_locals[&vty];
                let cv = b.capture_parent_local(*v_dec_loc, v_dec_name, false, false)?;
                b.emit(Instruction::GetVarRef(cv));
                b.emit(Instruction::GetArg(0));
                b.emit(Instruction::Call(1));
                b.emit(Instruction::Return);
                b.bind_label(next_arm)?;
            }
            emit_throw(&mut b, "PUI106: unknown discriminated union variant tag")?;
        }
    }

    b.finish("__pui_codecs.ts", schemas)
}
