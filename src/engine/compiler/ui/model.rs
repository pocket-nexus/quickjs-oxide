//! Model layout analysis, `PUI1xx` type and ownership checks, `PackedStruct` key
//! reordering, deterministic `schema` structure hashing, and pure-borrowing codecs
//! (`docs/perceus-ui/programming-model.md#3-the-model`,
//! `docs/perceus-ui/implementation.md#24-model-layout`).
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::ast::{
    AssignOp, UiArrayElem, UiArrowBody, UiBindingPattern, UiCallArg, UiExpr, UiFieldDecl,
    UiForInit, UiJsxAttr, UiJsxAttrValue, UiJsxChild, UiJsxNode, UiObjProp, UiStmt, UiType,
    UnaryOp,
};
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiFixEdit, UiSpan};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ResolvedSymbol, ResolvedTypeRef,
};

pub type ModelStructId = usize;
pub type DomainId = usize;

/// Canonical resolved model type in Perceus-UI.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ModelType {
    Number,
    Boolean,
    String,
    /// Union of string literals (`"all" | "active" | "done"`).
    StringEnum(Vec<String>),
    /// Packed struct (`interface` or concrete object type).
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
}

impl ModelType {
    #[must_use]
    pub fn is_scalar_or_string(&self) -> bool {
        matches!(
            self,
            Self::Number | Self::Boolean | Self::String | Self::StringEnum(_)
        ) || matches!(self, Self::Nullable(inner) if inner.is_scalar_or_string())
    }

    #[must_use]
    pub fn is_non_scalar_heap(&self) -> bool {
        !self.is_scalar_or_string()
    }

    /// TypeScript type annotation spelling in the unified generated unit.
    #[must_use]
    pub fn ts_type_str(&self, structs: &[ModelStruct]) -> String {
        match self {
            Self::Number => "number".to_owned(),
            Self::Boolean => "boolean".to_owned(),
            Self::String | Self::StringEnum(_) => "string".to_owned(),
            Self::Struct(id) => structs[*id].ts_name.clone(),
            Self::Array(elem) => {
                let inner = elem.ts_type_str(structs);
                if inner.contains('|') {
                    format!("({inner})[]")
                } else {
                    format!("{inner}[]")
                }
            }
            Self::DiscriminatedUnion { variants, .. } => variants
                .iter()
                .map(|(_, sid)| structs[*sid].ts_name.as_str())
                .collect::<Vec<_>>()
                .join(" | "),
            Self::Nullable(inner) => format!("{} | null", inner.ts_type_str(structs)),
        }
    }

    /// Deterministic identifier slug for codec function names (`__pui_encode_<slug>`).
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
}

/// Mask domain: `0` is the root `Model`; `1..` are distinct array element types.
#[derive(Clone, Debug)]
pub struct MaskDomain {
    pub id: DomainId,
    pub name: String,
    pub root_type: ModelType,
}

/// Complete model layout, struct table, mask domains, codecs registry, and `schema` hash.
#[derive(Clone, Debug)]
pub struct ModelLayout {
    pub root_type: Option<ModelType>,
    pub root_struct: Option<ModelStructId>,
    pub structs: Vec<ModelStruct>,
    pub domains: Vec<MaskDomain>,
    pub elem_type_to_domain: BTreeMap<ModelType, DomainId>,
    /// Additional types referenced by `encode(x)` / `decode<T>(s)` calls.
    pub codec_types: BTreeSet<ModelType>,
    pub schema_hash: String,
}

impl ModelLayout {
    /// Resolve the `ModelType` reached by following `fields` from `start`.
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
            _ => None,
        }
    }

    /// Find matching `ModelStructId` for an object literal under an expected `ModelType`
    /// (including discriminated union variant selection by tag literal, or field-set match!).
    #[must_use]
    pub fn match_literal_struct(
        &self,
        props: &[UiObjProp],
        expected: Option<&ModelType>,
    ) -> Option<ModelStructId> {
        if let Some(exp) = expected {
            match exp {
                ModelType::Struct(sid) => return Some(*sid),
                ModelType::Nullable(inner) => return self.match_literal_struct(props, Some(inner)),
                ModelType::DiscriminatedUnion {
                    tag_field,
                    variants,
                } => {
                    for p in props {
                        if let UiObjProp::KeyVal { key, value, .. } = p
                            && key == tag_field
                        {
                            let lit = match value.peel_parens() {
                                UiExpr::String(s, _) => Some(s.clone()),
                                UiExpr::Bool(b, _) => Some(b.to_string()),
                                _ => None,
                            };
                            if let Some(l) = lit
                                && let Some((_, sid)) = variants.iter().find(|(tag, _)| *tag == l)
                            {
                                return Some(*sid);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Fallback: unique exact field-set match against known `ModelStruct`s!
        let mut keys: Vec<&str> = Vec::new();
        for p in props {
            match p {
                UiObjProp::KeyVal { key, .. } => keys.push(key.as_str()),
                _ => return None,
            }
        }
        keys.sort_unstable();
        let mut matched: Option<ModelStructId> = None;
        for st in &self.structs {
            if st.fields.len() != keys.len() {
                continue;
            }
            // Check tag literal if variant struct
            if let Some((tf, tv)) = &st.tag_literal {
                let tag_ok = props.iter().any(|p| {
                    matches!(p, UiObjProp::KeyVal { key, value, .. }
                    if key == tf && match value.peel_parens() {
                        UiExpr::String(s, _) => s == tv,
                        UiExpr::Bool(b, _) => (*b && tv == "true") || (!*b && tv == "false"),
                        _ => false,
                    })
                });
                if !tag_ok {
                    continue;
                }
            }
            let mut st_keys: Vec<&str> = st.fields.iter().map(|f| f.name.as_str()).collect();
            st_keys.sort_unstable();
            if st_keys == keys {
                if matched.is_some() {
                    return None; // ambiguous without type annotation
                }
                matched = Some(st.id);
            }
        }
        matched
    }
}

/// Analyze the application's `Model` type, validate all `PUI1xx` rules, register all
/// `PackedStruct` layouts and domains, and compute the deterministic `schema` hash.
pub fn analyze_model(prog: &mut LinkedProgram) -> ModelLayout {
    let mut builder = ModelBuilder {
        prog,
        structs: Vec::new(),
        iface_cache: BTreeMap::new(),
        visiting_ifaces: BTreeSet::new(),
        domains: Vec::new(),
        elem_type_to_domain: BTreeMap::new(),
        codec_types: BTreeSet::new(),
    };

    let root_type = builder.discover_root_model_type();
    let root_struct = match &root_type {
        Some(ModelType::Struct(sid)) => Some(*sid),
        _ => None,
    };

    if let Some(rt) = &root_type {
        builder.domains.push(MaskDomain {
            id: 0,
            name: "root".to_owned(),
            root_type: rt.clone(),
        });
        builder.codec_types.insert(rt.clone());
        builder.collect_domains_and_codecs(rt);
    }

    // Also resolve types of every reachable `tx(...)` draft slice (`Draft<Todo>`, etc.)
    // and any explicit `decode<T>(...)` type arguments!
    let reachable_txs: Vec<usize> = builder.prog.reachable_txs.iter().copied().collect();
    for tid in reachable_txs {
        let mod_id = builder.prog.txs[tid].module_id;
        let d_ty = builder.prog.txs[tid].draft_param.ty.clone();
        if let Some(ty) = d_ty
            && let Some(inner) = unwrap_focus_or_draft(&ty)
            && let Some(mty) = builder.lower_model_type(mod_id, inner, &BTreeMap::new())
        {
            builder.collect_domains_and_codecs(&mty);
        }
    }
    builder.discover_explicit_codec_calls();

    let schema_hash =
        compute_schema_hash(root_type.as_ref(), &builder.structs, &builder.prog.buffers);

    let layout = ModelLayout {
        root_type,
        root_struct,
        structs: builder.structs,
        domains: builder.domains,
        elem_type_to_domain: builder.elem_type_to_domain,
        codec_types: builder.codec_types,
        schema_hash,
    };

    // Check `PUI110` (tree ownership / duplicate object assignment) and `PUI120` (layout-destroying ops)
    check_ownership_and_layout_ops(prog, &layout);

    layout
}

pub fn unwrap_focus_or_draft(ty: &UiType) -> Option<&UiType> {
    if let UiType::Ref {
        name, type_args, ..
    } = ty
        && matches!(name.as_str(), "Focus" | "Draft")
        && type_args.len() == 1
    {
        return Some(&type_args[0]);
    }
    Some(ty)
}

#[must_use]
pub fn is_focus_wrapper(ty: &UiType) -> bool {
    matches!(
        ty,
        UiType::Ref { name, type_args, .. }
            if matches!(name.as_str(), "Focus" | "Draft") && type_args.len() == 1
    )
}

/// Check if a type is a flat scalar/string or flat record of scalars/strings (`PUI220` & port args).
/// Returns `Ok(FlatArgShape)` or `Err(())`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlatArgShape {
    Number,
    Boolean,
    String,
    Record(Vec<(String, FlatScalarKind)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlatScalarKind {
    Number,
    Boolean,
    String,
    NullableString,
    NullableNumber,
}

pub fn classify_flat_arg_type(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    ty: &UiType,
) -> Option<FlatArgShape> {
    if let Some(sk) = classify_flat_scalar(prog, mod_id, ty) {
        return Some(match sk {
            FlatScalarKind::Number | FlatScalarKind::NullableNumber => FlatArgShape::Number,
            FlatScalarKind::Boolean => FlatArgShape::Boolean,
            FlatScalarKind::String | FlatScalarKind::NullableString => FlatArgShape::String,
        });
    }
    match ty {
        UiType::Object(obj) => {
            if obj.index_signature.is_some()
                || obj.mapped_type.is_some()
                || obj.method_signature.is_some()
            {
                return None;
            }
            let mut fields = Vec::new();
            for f in &obj.fields {
                let sk = classify_flat_scalar(prog, mod_id, &f.ty)?;
                fields.push((f.name.clone(), sk));
            }
            Some(FlatArgShape::Record(fields))
        }
        UiType::Ref {
            name, type_args, ..
        } => {
            // Built-in `Result<T, E = string>` -> flattened into `(ok: boolean, value: T, error: E)`!
            if name == "Result" {
                let val_ty = type_args.first()?;
                let err_sk = match type_args.get(1) {
                    Some(et) => classify_flat_scalar(prog, mod_id, et)?,
                    None => FlatScalarKind::String,
                };
                if let Some(val_sk) = classify_flat_scalar(prog, mod_id, val_ty) {
                    return Some(FlatArgShape::Record(vec![
                        ("ok".to_owned(), FlatScalarKind::Boolean),
                        ("value".to_owned(), val_sk),
                        ("error".to_owned(), err_sk),
                    ]));
                }
                if let Some(FlatArgShape::Record(sub_fields)) =
                    classify_flat_arg_type(prog, mod_id, val_ty)
                {
                    let mut fields = Vec::with_capacity(sub_fields.len() + 2);
                    fields.push(("ok".to_owned(), FlatScalarKind::Boolean));
                    for (sf_name, sf_kind) in sub_fields {
                        fields.push((format!("value.{sf_name}"), sf_kind));
                    }
                    fields.push(("error".to_owned(), err_sk));
                    return Some(FlatArgShape::Record(fields));
                }
                return None;
            }
            match prog.resolve_type(mod_id, name)? {
                ResolvedTypeRef::Interface(iid) => {
                    let iface = &prog.interfaces[iid];
                    if !iface.decl.type_params.is_empty()
                        || iface.decl.obj.index_signature.is_some()
                        || iface.decl.obj.mapped_type.is_some()
                    {
                        return None;
                    }
                    let mut fields = Vec::new();
                    for f in &iface.decl.obj.fields {
                        let sk = classify_flat_scalar(prog, iface.module_id, &f.ty)?;
                        fields.push((f.name.clone(), sk));
                    }
                    Some(FlatArgShape::Record(fields))
                }
                ResolvedTypeRef::TypeAlias(aid) => {
                    let ta = &prog.type_aliases[aid];
                    if !ta.decl.type_params.is_empty() {
                        return None;
                    }
                    classify_flat_arg_type(prog, ta.module_id, &ta.decl.ty)
                }
                ResolvedTypeRef::ConstEnum(_) => Some(FlatArgShape::Number),
                ResolvedTypeRef::Builtin(_) => None,
            }
        }
        _ => None,
    }
}

fn classify_flat_scalar(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    ty: &UiType,
) -> Option<FlatScalarKind> {
    match ty {
        UiType::Number(_) | UiType::NumberLit(..) => Some(FlatScalarKind::Number),
        UiType::Boolean(_) | UiType::BoolLit(..) => Some(FlatScalarKind::Boolean),
        UiType::String(_) | UiType::StringLit(..) => Some(FlatScalarKind::String),
        UiType::Union(parts, _) => {
            let non_null: Vec<&UiType> = parts
                .iter()
                .filter(|p| !matches!(p, UiType::Null(_) | UiType::Undefined(_)))
                .collect();
            let has_null = non_null.len() < parts.len();
            if non_null
                .iter()
                .all(|p| matches!(p, UiType::String(_) | UiType::StringLit(..)))
            {
                return Some(if has_null {
                    FlatScalarKind::NullableString
                } else {
                    FlatScalarKind::String
                });
            }
            if non_null
                .iter()
                .all(|p| matches!(p, UiType::Number(_) | UiType::NumberLit(..)))
            {
                return Some(if has_null {
                    FlatScalarKind::NullableNumber
                } else {
                    FlatScalarKind::Number
                });
            }
            if non_null
                .iter()
                .all(|p| matches!(p, UiType::Boolean(_) | UiType::BoolLit(..)))
                && !has_null
            {
                return Some(FlatScalarKind::Boolean);
            }
            None
        }
        UiType::Ref {
            name, type_args, ..
        } if type_args.is_empty() => match prog.resolve_type(mod_id, name)? {
            ResolvedTypeRef::ConstEnum(cid) => {
                let all_num = prog.const_enums[cid].decl.members.iter().all(|(_, v)| {
                    matches!(
                        v,
                        crate::engine::compiler::ui::ast::ConstEnumValue::Int(_)
                            | crate::engine::compiler::ui::ast::ConstEnumValue::Float(_)
                    )
                });
                Some(if all_num {
                    FlatScalarKind::Number
                } else {
                    FlatScalarKind::String
                })
            }
            ResolvedTypeRef::TypeAlias(aid) => {
                let ta = &prog.type_aliases[aid];
                if ta.decl.type_params.is_empty() {
                    classify_flat_scalar(prog, ta.module_id, &ta.decl.ty)
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    }
}

struct ModelBuilder<'a> {
    prog: &'a mut LinkedProgram,
    structs: Vec<ModelStruct>,
    iface_cache: BTreeMap<String, ModelStructId>,
    visiting_ifaces: BTreeSet<String>,
    domains: Vec<MaskDomain>,
    elem_type_to_domain: BTreeMap<ModelType, DomainId>,
    codec_types: BTreeSet<ModelType>,
}

impl<'a> ModelBuilder<'a> {
    fn discover_root_model_type(&mut self) -> Option<ModelType> {
        let entry_mod = self.prog.entry_module;
        if let Some(app) = self.prog.app.clone() {
            // 1. From `init(): Model` return type annotation
            if let ResolvedSymbol::Helper(hid) = app.init_sym {
                let h_mod = self.prog.helpers[hid].module_id;
                if let Some(ret_ty) = self.prog.helpers[hid].ret_ty.clone() {
                    return self.lower_model_type(h_mod, &ret_ty, &BTreeMap::new());
                }
            }
            // 2. From root `view(m: Focus<Model>)` first parameter type
            if let ResolvedSymbol::Component(cid) = app.view_sym {
                let c_mod = self.prog.components[cid].module_id;
                if let Some(first_p) = self.prog.components[cid].params.first().cloned()
                    && let Some(pty) = &first_p.ty
                    && let Some(unwrapped) = unwrap_focus_or_draft(pty)
                {
                    return self.lower_model_type(c_mod, unwrapped, &BTreeMap::new());
                }
            }
        }
        // 3. Fallback: explicit `interface Model` or `type Model` in entry module (useful when `check` runs on partial files!)
        if let Some(tref) = self.prog.resolve_type(entry_mod, "Model") {
            let synth_ref = UiType::Ref {
                name: "Model".to_owned(),
                type_args: Vec::new(),
                span: Span::default(),
            };
            let _ = tref;
            return self.lower_model_type(entry_mod, &synth_ref, &BTreeMap::new());
        }
        // 4. Validate all interfaces in entry module if no `Model` found yet so `PUI1xx` diagnostics still surface!
        let iface_ids: Vec<usize> = (0..self.prog.interfaces.len())
            .filter(|&i| self.prog.interfaces[i].module_id == entry_mod)
            .collect();
        for iid in iface_ids {
            let _ = self.lower_interface(iid, &[]);
        }
        None
    }

    fn collect_domains_and_codecs(&mut self, ty: &ModelType) {
        match ty {
            ModelType::Struct(sid) => {
                let fields = self.structs[*sid].fields.clone();
                for f in fields {
                    self.collect_domains_and_codecs(&f.ty);
                }
            }
            ModelType::Array(elem) => {
                if !self.elem_type_to_domain.contains_key(elem.as_ref()) {
                    let dom_id = self.domains.len();
                    let slug = elem.codec_slug(&self.structs);
                    self.domains.push(MaskDomain {
                        id: dom_id,
                        name: format!("elem_{slug}"),
                        root_type: (**elem).clone(),
                    });
                    self.elem_type_to_domain.insert((**elem).clone(), dom_id);
                }
                self.codec_types.insert(ty.clone());
                self.codec_types.insert((**elem).clone());
                self.collect_domains_and_codecs(elem);
            }
            ModelType::DiscriminatedUnion { variants, .. } => {
                for (_, sid) in variants.clone() {
                    self.collect_domains_and_codecs(&ModelType::Struct(sid));
                }
            }
            ModelType::Nullable(inner) => self.collect_domains_and_codecs(inner),
            _ => {}
        }
    }

    fn discover_explicit_codec_calls(&mut self) {
        // Scan all reachable functions for `decode<T>(...)` so `decode` codecs exist for `T`!
        let mut type_sites: Vec<(ModuleId, UiType)> = Vec::new();
        for &tid in &self.prog.reachable_txs {
            let m = self.prog.txs[tid].module_id;
            collect_decode_types_in_stmts(self.prog, m, &self.prog.txs[tid].body, &mut type_sites);
        }
        for &hid in &self.prog.reachable_helpers {
            let m = self.prog.helpers[hid].module_id;
            collect_decode_types_in_stmts(
                self.prog,
                m,
                &self.prog.helpers[hid].body,
                &mut type_sites,
            );
        }
        for (mod_id, uty) in type_sites {
            if let Some(mty) = self.lower_model_type(mod_id, &uty, &BTreeMap::new()) {
                self.codec_types.insert(mty.clone());
                self.collect_domains_and_codecs(&mty);
            }
        }
    }

    fn lower_model_type(
        &mut self,
        mod_id: ModuleId,
        ty: &UiType,
        subst: &BTreeMap<String, ModelType>,
    ) -> Option<ModelType> {
        match ty {
            UiType::Number(_) | UiType::NumberLit(..) => Some(ModelType::Number),
            UiType::Boolean(_) | UiType::BoolLit(..) => Some(ModelType::Boolean),
            UiType::String(_) => Some(ModelType::String),
            UiType::StringLit(s, _) => Some(ModelType::StringEnum(vec![s.clone()])),
            UiType::Any(sp) => {
                let ui_sp = self.prog.span_of(mod_id, *sp);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI104",
                    ui_sp,
                    "`any` is not allowed in a Perceus-UI model type.",
                    "Declare a concrete `interface` or primitive type so `PackedStruct` layout is statically known.",
                ));
                None
            }
            UiType::Unknown(sp) | UiType::Undefined(sp) | UiType::Void(sp) | UiType::Never(sp) => {
                let ui_sp = self.prog.span_of(mod_id, *sp);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI104",
                    ui_sp,
                    "Dynamic or `unknown` types are not allowed in a Perceus-UI model type.",
                    "Use concrete types (and `T | null` instead of `undefined`).",
                ));
                None
            }
            UiType::Tuple(_, sp) => {
                let ui_sp = self.prog.span_of(mod_id, *sp);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI105",
                    ui_sp,
                    "Tuple types are not allowed in the model.",
                    "Declare an `interface` with named fields instead of a positional tuple.",
                ));
                None
            }
            UiType::Function { span, .. } => {
                let ui_sp = self.prog.span_of(mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI103",
                    ui_sp,
                    "Functions and closures cannot be stored in the model.",
                    "Store plain data (an identifier or enum tag) in the model instead of a callback.",
                ));
                None
            }
            UiType::Array(elem, _) => {
                let inner = self.lower_model_type(mod_id, elem, subst)?;
                Some(ModelType::Array(Box::new(inner)))
            }
            UiType::Object(obj) => {
                let sid = self.lower_anon_object_type(mod_id, "Anon", obj, subst, None)?;
                Some(ModelType::Struct(sid))
            }
            UiType::Union(parts, sp) => self.lower_union_type(mod_id, parts, *sp, subst),
            UiType::Intersection(parts, sp) => {
                // Merge object fields of intersection members
                let mut merged_fields: Vec<ModelStructField> = Vec::new();
                for p in parts {
                    let Some(ModelType::Struct(sid)) = self.lower_model_type(mod_id, p, subst)
                    else {
                        let ui_sp = self.prog.span_of(mod_id, *sp);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI104",
                            ui_sp,
                            "Unsupported intersection type in model.",
                            "Combine fields using `interface Derived extends Base { ... }`.",
                        ));
                        return None;
                    };
                    for f in self.structs[sid].fields.clone() {
                        if let Some(ex) = merged_fields.iter_mut().find(|ef| ef.name == f.name) {
                            ex.ty = f.ty;
                        } else {
                            merged_fields.push(f);
                        }
                    }
                }
                if merged_fields.len() > 64 {
                    let ui_sp = self.prog.span_of(mod_id, *sp);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI102",
                        ui_sp,
                        format!(
                            "Model struct has {} fields (maximum is 64).",
                            merged_fields.len()
                        ),
                        "Group related fields into nested `interface`s.",
                    ));
                    return None;
                }
                let sid = self.structs.len();
                let ts_name = format!("__PuiStruct_{sid}");
                self.structs.push(ModelStruct {
                    id: sid,
                    original_name: ts_name.clone(),
                    ts_name,
                    fields: merged_fields,
                    tag_literal: None,
                });
                Some(ModelType::Struct(sid))
            }
            UiType::Ref {
                name,
                type_args,
                span,
            } => {
                if type_args.is_empty()
                    && let Some(bound) = subst.get(name)
                {
                    return Some(bound.clone());
                }

                // Forbidden typed arrays in model (`PUI107`)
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
                        | "BigInt64Array"
                        | "BigUint64Array"
                        | "ArrayBuffer"
                        | "DataView"
                ) {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI107",
                        ui_sp,
                        format!("Typed array `{name}` cannot live inside the linear model tree."),
                        format!("Declare a top-level numeric workspace `export const data = buffer({name}, length);` instead."),
                    ));
                    return None;
                }

                // Forbidden JS built-in classes (`PUI103`)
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
                ) {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI103",
                        ui_sp,
                        format!("`{name}` instances are not allowed in the model."),
                        "Use plain `interface` structs, numeric timestamps, or `T[]` arrays sorted by key.",
                    ));
                    return None;
                }

                // Dynamic `Record<string, T>` (`PUI104`)
                if name == "Record" {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI104",
                        ui_sp,
                        "Index-signature `Record<K, V>` maps are not allowed in the model.",
                        "Use an `interface` with fixed named fields, or a `T[]` array of `{ key, value }` entries.",
                    ));
                    return None;
                }

                // Built-in `AsyncData<T, E = string>` discriminated union!
                if name == "AsyncData" {
                    let data_uty = type_args.first()?;
                    let data_mty = self.lower_model_type(mod_id, data_uty, subst)?;
                    let err_mty = match type_args.get(1) {
                        Some(e_uty) => self.lower_model_type(mod_id, e_uty, subst)?,
                        None => ModelType::String,
                    };
                    return Some(self.build_async_data_union(data_mty, err_mty));
                }

                // Built-in `Result<T, E = string>` discriminated union!
                if name == "Result" {
                    let val_uty = type_args.first()?;
                    let val_mty = self.lower_model_type(mod_id, val_uty, subst)?;
                    let err_mty = match type_args.get(1) {
                        Some(e_uty) => self.lower_model_type(mod_id, e_uty, subst)?,
                        None => ModelType::String,
                    };
                    return Some(self.build_result_union(val_mty, err_mty));
                }

                let mut lowered_args = Vec::new();
                for ta in type_args {
                    lowered_args.push(self.lower_model_type(mod_id, ta, subst)?);
                }

                match self.prog.resolve_type(mod_id, name) {
                    Some(ResolvedTypeRef::Interface(iid)) => {
                        let sid = self.lower_interface(iid, &lowered_args)?;
                        Some(ModelType::Struct(sid))
                    }
                    Some(ResolvedTypeRef::TypeAlias(aid)) => {
                        let ta_mod = self.prog.type_aliases[aid].module_id;
                        let ta_params = self.prog.type_aliases[aid].decl.type_params.clone();
                        let ta_body = self.prog.type_aliases[aid].decl.ty.clone();
                        let mut child_subst = BTreeMap::new();
                        for (p, a) in ta_params.iter().zip(lowered_args.iter()) {
                            child_subst.insert(p.clone(), a.clone());
                        }
                        self.lower_model_type(ta_mod, &ta_body, &child_subst)
                    }
                    Some(ResolvedTypeRef::ConstEnum(cid)) => {
                        let all_num =
                            self.prog.const_enums[cid]
                                .decl
                                .members
                                .iter()
                                .all(|(_, v)| {
                                    matches!(
                                    v,
                                    crate::engine::compiler::ui::ast::ConstEnumValue::Int(_)
                                        | crate::engine::compiler::ui::ast::ConstEnumValue::Float(_)
                                )
                                });
                        Some(if all_num {
                            ModelType::Number
                        } else {
                            ModelType::String
                        })
                    }
                    Some(ResolvedTypeRef::Builtin(b)) if b.starts_with("class:") => {
                        let cname = &b["class:".len()..];
                        let ui_sp = self.prog.span_of(mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI103",
                            ui_sp,
                            format!("Class `{cname}` instances are not allowed in the model."),
                            format!("Replace `class {cname}` with `interface {cname}` holding plain fields."),
                        ));
                        None
                    }
                    _ => {
                        let ui_sp = self.prog.span_of(mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI104",
                            ui_sp,
                            format!("Unknown or unsupported model type `{name}`."),
                            "Declare a concrete `interface` or `type` alias.",
                        ));
                        None
                    }
                }
            }
            UiType::Null(sp) => {
                let ui_sp = self.prog.span_of(mod_id, *sp);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI104",
                    ui_sp,
                    "Standalone `null` field has no concrete value type.",
                    "Write `T | null` with a concrete type `T`.",
                ));
                None
            }
        }
    }

    fn build_async_data_union(&mut self, data_ty: ModelType, err_ty: ModelType) -> ModelType {
        let slug = format!(
            "AsyncData_{}_{}",
            data_ty.codec_slug(&self.structs),
            err_ty.codec_slug(&self.structs)
        );
        let mk_variant = |structs: &mut Vec<ModelStruct>,
                          cache: &mut BTreeMap<String, ModelStructId>,
                          tag: &str,
                          extra: Option<(&str, ModelType)>|
         -> ModelStructId {
            let key = format!("__builtin::{slug}::{tag}");
            if let Some(&id) = cache.get(&key) {
                return id;
            }
            let id = structs.len();
            let mut fields = vec![ModelStructField {
                name: "status".to_owned(),
                ty: ModelType::StringEnum(vec![tag.to_owned()]),
            }];
            if let Some((ename, ety)) = extra {
                fields.push(ModelStructField {
                    name: ename.to_owned(),
                    ty: ety,
                });
            }
            let ts_name = format!("__PuiVar_{slug}_{tag}");
            structs.push(ModelStruct {
                id,
                original_name: ts_name.clone(),
                ts_name,
                fields,
                tag_literal: Some(("status".to_owned(), tag.to_owned())),
            });
            cache.insert(key, id);
            id
        };
        let idle = mk_variant(&mut self.structs, &mut self.iface_cache, "idle", None);
        let loading = mk_variant(&mut self.structs, &mut self.iface_cache, "loading", None);
        let ready = mk_variant(
            &mut self.structs,
            &mut self.iface_cache,
            "ready",
            Some(("data", data_ty)),
        );
        let error = mk_variant(
            &mut self.structs,
            &mut self.iface_cache,
            "error",
            Some(("error", err_ty)),
        );
        ModelType::DiscriminatedUnion {
            tag_field: "status".to_owned(),
            variants: vec![
                ("idle".to_owned(), idle),
                ("loading".to_owned(), loading),
                ("ready".to_owned(), ready),
                ("error".to_owned(), error),
            ],
        }
    }

    fn build_result_union(&mut self, val_ty: ModelType, err_ty: ModelType) -> ModelType {
        let slug = format!(
            "Result_{}_{}",
            val_ty.codec_slug(&self.structs),
            err_ty.codec_slug(&self.structs)
        );
        let ok_id = self.structs.len();
        self.structs.push(ModelStruct {
            id: ok_id,
            original_name: format!("__PuiVar_{slug}_ok"),
            ts_name: format!("__PuiVar_{slug}_ok"),
            fields: vec![
                ModelStructField {
                    name: "ok".to_owned(),
                    ty: ModelType::Boolean,
                },
                ModelStructField {
                    name: "value".to_owned(),
                    ty: val_ty,
                },
            ],
            tag_literal: Some(("ok".to_owned(), "true".to_owned())),
        });
        let err_id = self.structs.len();
        self.structs.push(ModelStruct {
            id: err_id,
            original_name: format!("__PuiVar_{slug}_err"),
            ts_name: format!("__PuiVar_{slug}_err"),
            fields: vec![
                ModelStructField {
                    name: "ok".to_owned(),
                    ty: ModelType::Boolean,
                },
                ModelStructField {
                    name: "error".to_owned(),
                    ty: err_ty,
                },
            ],
            tag_literal: Some(("ok".to_owned(), "false".to_owned())),
        });
        ModelType::DiscriminatedUnion {
            tag_field: "ok".to_owned(),
            variants: vec![("true".to_owned(), ok_id), ("false".to_owned(), err_id)],
        }
    }

    fn lower_union_type(
        &mut self,
        mod_id: ModuleId,
        parts: &[UiType],
        span: Span,
        subst: &BTreeMap<String, ModelType>,
    ) -> Option<ModelType> {
        let mut has_null = false;
        let mut non_null: Vec<&UiType> = Vec::new();
        for p in parts {
            if matches!(p, UiType::Null(_)) {
                has_null = true;
            } else if let UiType::Undefined(usp) = p {
                let ui_sp = self.prog.span_of(mod_id, *usp);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI101",
                    ui_sp,
                    "`undefined` is not allowed in model unions; optional values use `T | null`.",
                    "Replace `undefined` with `null`.",
                ));
                return None;
            } else {
                non_null.push(p);
            }
        }

        if non_null.is_empty() {
            return None;
        }

        let core_ty = if non_null.len() == 1 {
            self.lower_model_type(mod_id, non_null[0], subst)?
        } else if non_null.iter().all(|p| matches!(p, UiType::StringLit(..))) {
            let mut lits = Vec::new();
            for p in &non_null {
                if let UiType::StringLit(s, _) = p {
                    lits.push(s.clone());
                }
            }
            ModelType::StringEnum(lits)
        } else if non_null.iter().all(|p| matches!(p, UiType::BoolLit(..))) {
            ModelType::Boolean
        } else if non_null.iter().all(|p| matches!(p, UiType::NumberLit(..))) {
            ModelType::Number
        } else {
            // Discriminated union: every branch must be an object/interface sharing a literal-typed tag field!
            self.lower_discriminated_union(mod_id, &non_null, span, subst)?
        };

        if has_null {
            Some(ModelType::Nullable(Box::new(core_ty)))
        } else {
            Some(core_ty)
        }
    }

    fn lower_discriminated_union(
        &mut self,
        mod_id: ModuleId,
        branches: &[&UiType],
        span: Span,
        subst: &BTreeMap<String, ModelType>,
    ) -> Option<ModelType> {
        // Resolve each branch's raw object fields to find the common literal tag field
        let mut resolved_branches: Vec<(ModuleId, Vec<UiFieldDecl>)> = Vec::new();
        for &b in branches {
            match b {
                UiType::Object(obj) => {
                    if !self.check_object_signatures(mod_id, obj) {
                        return None;
                    }
                    resolved_branches.push((mod_id, obj.fields.clone()));
                }
                UiType::Ref {
                    name, type_args, ..
                } if type_args.is_empty() => match self.prog.resolve_type(mod_id, name) {
                    Some(ResolvedTypeRef::Interface(iid)) => {
                        let imod = self.prog.interfaces[iid].module_id;
                        let obj = self.prog.interfaces[iid].decl.obj.clone();
                        if !self.check_object_signatures(imod, &obj) {
                            return None;
                        }
                        resolved_branches.push((imod, obj.fields));
                    }
                    Some(ResolvedTypeRef::TypeAlias(aid)) => {
                        let amod = self.prog.type_aliases[aid].module_id;
                        if let UiType::Object(obj) = self.prog.type_aliases[aid].decl.ty.clone() {
                            if !self.check_object_signatures(amod, &obj) {
                                return None;
                            }
                            resolved_branches.push((amod, obj.fields));
                        } else {
                            let ui_sp = self.prog.span_of(mod_id, span);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI104",
                                ui_sp,
                                "Non-discriminated union is not allowed in the model.",
                                "Give each union variant an object shape with a literal tag field (e.g. `{ kind: \"a\"; ... } | { kind: \"b\"; ... }`).",
                            ));
                            return None;
                        }
                    }
                    _ => {
                        let ui_sp = self.prog.span_of(mod_id, span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI104",
                            ui_sp,
                            "Union branches in the model must be string literals, `T | null`, or discriminated object variants.",
                            "Give each union branch a literal discriminant field.",
                        ));
                        return None;
                    }
                },
                _ => {
                    let ui_sp = self.prog.span_of(mod_id, span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI104",
                        ui_sp,
                        "Unsupported union type in the model.",
                        "Use `T | null`, a string-literal union, or a discriminated union of object types.",
                    ));
                    return None;
                }
            }
        }

        // Find a field present in every branch with a distinct string or boolean literal type!
        let mut tag_field: Option<String> = None;
        if let Some((_, first_fields)) = resolved_branches.first() {
            'cand: for ff in first_fields {
                let mut seen_tags = BTreeSet::new();
                for (_, bf) in &resolved_branches {
                    let Some(matching) = bf.iter().find(|f| f.name == ff.name && !f.optional)
                    else {
                        continue 'cand;
                    };
                    let Some(lit) = extract_tag_literal(&matching.ty) else {
                        continue 'cand;
                    };
                    if !seen_tags.insert(lit) {
                        continue 'cand;
                    }
                }
                tag_field = Some(ff.name.clone());
                break;
            }
        }

        let Some(tag_field) = tag_field else {
            let ui_sp = self.prog.span_of(mod_id, span);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI104",
                ui_sp,
                "Object union in the model has no unique literal discriminant field.",
                "Add a shared literal tag field such as `kind: \"a\"` / `kind: \"b\"` to every variant.",
            ));
            return None;
        };

        let mut variants = Vec::new();
        for (v_idx, (bmod, bfields)) in resolved_branches.iter().enumerate() {
            let tag_val = bfields
                .iter()
                .find(|f| f.name == tag_field)
                .and_then(|f| extract_tag_literal(&f.ty))
                .expect("verified above");
            let obj = crate::engine::compiler::ui::ast::UiObjectType {
                fields: bfields.clone(),
                index_signature: None,
                mapped_type: None,
                method_signature: None,
                span,
            };
            let v_name = format!("Variant_{v_idx}_{tag_val}");
            let sid = self.lower_anon_object_type(
                *bmod,
                &v_name,
                &obj,
                subst,
                Some((tag_field.clone(), tag_val.clone())),
            )?;
            variants.push((tag_val, sid));
        }

        Some(ModelType::DiscriminatedUnion {
            tag_field,
            variants,
        })
    }

    fn lower_interface(&mut self, iid: usize, type_args: &[ModelType]) -> Option<ModelStructId> {
        let iface = self.prog.interfaces[iid].clone();
        let mut cache_key = iface.mangled_name.clone();
        if !type_args.is_empty() {
            for ta in type_args {
                cache_key.push('_');
                cache_key.push_str(&ta.codec_slug(&self.structs));
            }
        }
        if let Some(&existing) = self.iface_cache.get(&cache_key) {
            return Some(existing);
        }
        // Recursive struct support (`next: Node | null`): pre-allocate slot before lowering fields!
        if !self.visiting_ifaces.insert(cache_key.clone()) {
            return self.iface_cache.get(&cache_key).copied();
        }

        if !self.check_object_signatures(iface.module_id, &iface.decl.obj) {
            self.visiting_ifaces.remove(&cache_key);
            return None;
        }

        let sid = self.structs.len();
        let ts_name = format!("__PuiS_{cache_key}");
        self.structs.push(ModelStruct {
            id: sid,
            original_name: iface.local_name.clone(),
            ts_name,
            fields: Vec::new(),
            tag_literal: None,
        });
        self.iface_cache.insert(cache_key.clone(), sid);

        let mut subst = BTreeMap::new();
        for (param_name, arg_ty) in iface.decl.type_params.iter().zip(type_args.iter()) {
            subst.insert(param_name.clone(), arg_ty.clone());
        }

        let mut fields: Vec<ModelStructField> = Vec::new();
        // Inherited `extends` bases first (matching `typescript.rs`!)
        for base_uty in &iface.decl.extends {
            if let Some(ModelType::Struct(base_sid)) =
                self.lower_model_type(iface.module_id, base_uty, &subst)
            {
                for bf in self.structs[base_sid].fields.clone() {
                    if let Some(ex) = fields.iter_mut().find(|f| f.name == bf.name) {
                        ex.ty = bf.ty;
                    } else {
                        fields.push(bf);
                    }
                }
            }
        }

        let mut had_field_err = false;
        for f in &iface.decl.obj.fields {
            if !self.validate_and_push_field(iface.module_id, f, &subst, &mut fields) {
                had_field_err = true;
            }
        }

        self.visiting_ifaces.remove(&cache_key);

        if fields.len() > 64 {
            let ui_sp = self.prog.span_of(iface.module_id, iface.decl.span);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI102",
                ui_sp,
                format!(
                    "Interface `{}` has {} fields, exceeding the 64-field `PackedStruct` limit.",
                    iface.local_name,
                    fields.len()
                ),
                "Group related fields into nested `interface`s so each struct has at most 64 fields.",
            ));
            return None;
        }
        if had_field_err {
            return None;
        }

        self.structs[sid].fields = fields;
        Some(sid)
    }

    fn lower_anon_object_type(
        &mut self,
        mod_id: ModuleId,
        hint_name: &str,
        obj: &crate::engine::compiler::ui::ast::UiObjectType,
        subst: &BTreeMap<String, ModelType>,
        tag_literal: Option<(String, String)>,
    ) -> Option<ModelStructId> {
        if !self.check_object_signatures(mod_id, obj) {
            return None;
        }
        let mut fields = Vec::new();
        let mut had_err = false;
        for f in &obj.fields {
            if !self.validate_and_push_field(mod_id, f, subst, &mut fields) {
                had_err = true;
            }
        }
        if fields.len() > 64 {
            let ui_sp = self.prog.span_of(mod_id, obj.span);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI102",
                ui_sp,
                format!("Object type has {} fields (maximum is 64).", fields.len()),
                "Split fields across nested `interface` declarations.",
            ));
            return None;
        }
        if had_err {
            return None;
        }
        let sid = self.structs.len();
        let clean: String = hint_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let ts_name = format!("__PuiAnon_{sid}_{clean}");
        self.structs.push(ModelStruct {
            id: sid,
            original_name: hint_name.to_owned(),
            ts_name,
            fields,
            tag_literal,
        });
        Some(sid)
    }

    fn check_object_signatures(
        &mut self,
        mod_id: ModuleId,
        obj: &crate::engine::compiler::ui::ast::UiObjectType,
    ) -> bool {
        let mut ok = true;
        if let Some(sp) = obj.index_signature {
            let ui_sp = self.prog.span_of(mod_id, sp);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI104",
                ui_sp,
                "Index signatures (`[key: string]: T`) are not allowed in model types.",
                "Replace dynamic dictionary keys with fixed named fields or a `T[]` array.",
            ));
            ok = false;
        }
        if let Some(sp) = obj.mapped_type {
            let ui_sp = self.prog.span_of(mod_id, sp);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI104",
                ui_sp,
                "Mapped types (`[K in ...]: T`) are not allowed in model types.",
                "Declare explicit fields in an `interface`.",
            ));
            ok = false;
        }
        if let Some(sp) = obj.method_signature {
            let ui_sp = self.prog.span_of(mod_id, sp);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI103",
                ui_sp,
                "Methods cannot be stored on model interfaces.",
                "Keep model interfaces data-only and write standalone functions or `tx(...)` transactions.",
            ));
            ok = false;
        }
        ok
    }

    fn validate_and_push_field(
        &mut self,
        mod_id: ModuleId,
        f: &UiFieldDecl,
        subst: &BTreeMap<String, ModelType>,
        fields: &mut Vec<ModelStructField>,
    ) -> bool {
        if f.optional {
            let full_sp = self.prog.span_of(mod_id, f.span);
            let src = &self.prog.modules[mod_id].ast.source;
            let ty_sp = f.ty.span();
            let raw_ty = src
                .get(ty_sp.start.byte_offset..ty_sp.end.byte_offset)
                .unwrap_or("unknown")
                .trim();
            let replacement = format!("{}: {} | null", f.name, raw_ty);
            let edit_end = ty_sp.end.byte_offset;
            let edit_span = UiSpan::from_bytes(
                &self.prog.modules[mod_id].logical_path,
                src,
                f.span.start.byte_offset,
                edit_end,
            );
            self.prog.diagnostics.push(
                UiDiagnostic::error(
                    "PUI101",
                    full_sp,
                    format!(
                        "Optional field `{}?: {}` disables `PackedStruct` layout.",
                        f.name, raw_ty
                    ),
                    format!("Write `{replacement}` and initialize empty fields to `null`."),
                )
                .with_fix(UiFixEdit {
                    description: "Replace optional `?` field with explicit `| null`".to_owned(),
                    span: edit_span,
                    replacement,
                }),
            );
            // Still validate the field's inner type so any nested errors are reported too
            let _ = self.lower_model_type(mod_id, &f.ty, subst);
            return false;
        }

        let Some(mty) = self.lower_model_type(mod_id, &f.ty, subst) else {
            return false;
        };
        if let Some(ex) = fields.iter_mut().find(|ef| ef.name == f.name) {
            ex.ty = mty;
        } else {
            fields.push(ModelStructField {
                name: f.name.clone(),
                ty: mty,
            });
        }
        true
    }
}

fn extract_tag_literal(ty: &UiType) -> Option<String> {
    match ty {
        UiType::StringLit(s, _) => Some(s.clone()),
        UiType::BoolLit(b, _) => Some(b.to_string()),
        _ => None,
    }
}

fn collect_decode_types_in_stmts(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    stmts: &[UiStmt],
    out: &mut Vec<(ModuleId, UiType)>,
) {
    for s in stmts {
        match s {
            UiStmt::Block(b, _) => collect_decode_types_in_stmts(prog, mod_id, b, out),
            UiStmt::Var { decls, .. } => {
                for d in decls {
                    if let Some(e) = &d.init {
                        collect_decode_types_in_expr(prog, mod_id, e, out);
                    }
                }
            }
            UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) => {
                collect_decode_types_in_expr(prog, mod_id, e, out);
            }
            UiStmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                collect_decode_types_in_expr(prog, mod_id, cond, out);
                collect_decode_types_in_stmts(prog, mod_id, std::slice::from_ref(then_branch), out);
                if let Some(el) = else_branch {
                    collect_decode_types_in_stmts(prog, mod_id, std::slice::from_ref(el), out);
                }
            }
            _ => {}
        }
    }
}

fn collect_decode_types_in_expr(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    expr: &UiExpr,
    out: &mut Vec<(ModuleId, UiType)>,
) {
    match expr {
        UiExpr::Call {
            callee,
            type_args,
            args,
            ..
        } => {
            if let Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Decode)) =
                prog.resolve_member_symbol(mod_id, callee)
                && let Some(ta) = type_args.first()
            {
                out.push((mod_id, ta.clone()));
            }
            collect_decode_types_in_expr(prog, mod_id, callee, out);
            for a in args {
                {
                    let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                    collect_decode_types_in_expr(prog, mod_id, e, out);
                }
            }
        }
        UiExpr::Object(props, _) => {
            for p in props {
                if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } = p {
                    collect_decode_types_in_expr(prog, mod_id, value, out);
                }
            }
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_decode_types_in_expr(prog, mod_id, cond, out);
            collect_decode_types_in_expr(prog, mod_id, then_expr, out);
            collect_decode_types_in_expr(prog, mod_id, else_expr, out);
        }
        UiExpr::Paren(e, _) | UiExpr::NonNull(e, _) | UiExpr::TypeAs { expr: e, .. } => {
            collect_decode_types_in_expr(prog, mod_id, e, out);
        }
        UiExpr::Binary { left, right, .. }
        | UiExpr::Assign {
            target: left,
            value: right,
            ..
        } => {
            collect_decode_types_in_expr(prog, mod_id, left, out);
            collect_decode_types_in_expr(prog, mod_id, right, out);
        }
        _ => {}
    }
}

/// Compute a deterministic 64-bit FNV-1a hex hash of the normalized model & workspace buffers.
fn compute_schema_hash(
    root: Option<&ModelType>,
    structs: &[ModelStruct],
    buffers: &[crate::engine::compiler::ui::module_graph::LinkedBuffer],
) -> String {
    let mut desc = String::new();
    if let Some(rt) = root {
        let mut visited = BTreeSet::new();
        append_type_signature(&mut desc, rt, structs, &mut visited);
    }
    for b in buffers {
        desc.push_str("|buf:");
        desc.push_str(&b.local_name);
        desc.push(':');
        desc.push_str(b.elem_kind.ctor_name());
        desc.push(':');
        desc.push_str(&b.length.to_string());
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in desc.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn append_type_signature(
    out: &mut String,
    ty: &ModelType,
    structs: &[ModelStruct],
    visited: &mut BTreeSet<ModelStructId>,
) {
    match ty {
        ModelType::Number => out.push('N'),
        ModelType::Boolean => out.push('B'),
        ModelType::String => out.push('S'),
        ModelType::StringEnum(vals) => {
            out.push_str("E(");
            for (i, v) in vals.iter().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                out.push_str(v);
            }
            out.push(')');
        }
        ModelType::Array(inner) => {
            out.push('[');
            append_type_signature(out, inner, structs, visited);
            out.push(']');
        }
        ModelType::Nullable(inner) => {
            out.push('?');
            append_type_signature(out, inner, structs, visited);
        }
        ModelType::Struct(sid) => {
            if !visited.insert(*sid) {
                out.push_str(&format!("@rec{sid}"));
                return;
            }
            out.push('{');
            for (i, f) in structs[*sid].fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&f.name);
                out.push(':');
                append_type_signature(out, &f.ty, structs, visited);
            }
            out.push('}');
            visited.remove(sid);
        }
        ModelType::DiscriminatedUnion {
            tag_field,
            variants,
        } => {
            out.push_str("U(");
            out.push_str(tag_field);
            for (tag, sid) in variants {
                out.push('|');
                out.push_str(tag);
                out.push('=');
                append_type_signature(out, &ModelType::Struct(*sid), structs, visited);
            }
            out.push(')');
        }
    }
}

// ---- PUI110 (Tree Ownership) & PUI120 (Layout-Destroying Operations) ----

fn check_ownership_and_layout_ops(prog: &mut LinkedProgram, layout: &ModelLayout) {
    let tx_ids: Vec<usize> = prog.reachable_txs.iter().copied().collect();
    for tid in tx_ids {
        let mod_id = prog.txs[tid].module_id;
        let draft_name = prog.txs[tid]
            .draft_param
            .ident_name()
            .unwrap_or("d")
            .to_owned();
        let draft_mty = prog.txs[tid]
            .draft_param
            .ty
            .as_ref()
            .and_then(unwrap_focus_or_draft)
            .and_then(|ut| resolve_existing_mty(prog, layout, mod_id, ut))
            .or_else(|| layout.root_type.clone());
        let body = prog.txs[tid].body.clone();
        let mut tracker = OwnershipTracker::new(mod_id, Some((draft_name, draft_mty)));
        tracker.check_stmts(prog, layout, &body);
    }

    let comp_ids: Vec<usize> = prog.reachable_components.iter().copied().collect();
    for cid in comp_ids {
        let mod_id = prog.components[cid].module_id;
        let mut model_vars = Vec::new();
        for p in &prog.components[cid].params {
            if let Some(pname) = p.ident_name() {
                model_vars.push((pname.to_owned(), layout.root_type.clone()));
            }
        }
        let body = prog.components[cid].body.clone();
        let mut tracker = OwnershipTracker::with_vars(mod_id, model_vars);
        tracker.check_stmts(prog, layout, &body);
    }

    let helper_ids: Vec<usize> = prog.reachable_helpers.iter().copied().collect();
    for hid in helper_ids {
        let mod_id = prog.helpers[hid].module_id;
        if prog.modules[mod_id].logical_path.starts_with("<builtin>/") {
            continue;
        }
        let mut model_vars = Vec::new();
        for p in &prog.helpers[hid].params {
            if let Some(pname) = p.ident_name()
                && p.ty
                    .as_ref()
                    .is_some_and(|t| is_focus_or_model_param(prog, mod_id, t))
            {
                model_vars.push((pname.to_owned(), layout.root_type.clone()));
            }
        }
        let body = prog.helpers[hid].body.clone();
        let mut tracker = OwnershipTracker::with_vars(mod_id, model_vars);
        tracker.check_stmts(prog, layout, &body);
    }
}

fn is_focus_or_model_param(prog: &LinkedProgram, mod_id: ModuleId, ty: &UiType) -> bool {
    match ty {
        UiType::Ref { name, .. } => {
            matches!(name.as_str(), "Focus" | "Draft")
                || matches!(
                    prog.resolve_type(mod_id, name),
                    Some(ResolvedTypeRef::Interface(_) | ResolvedTypeRef::TypeAlias(_))
                )
        }
        _ => false,
    }
}

fn resolve_existing_mty(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    uty: &UiType,
) -> Option<ModelType> {
    match uty {
        UiType::Ref { name, .. } => {
            if let Some(ResolvedTypeRef::Interface(iid)) = prog.resolve_type(mod_id, name) {
                let iname = &prog.interfaces[iid].local_name;
                return layout
                    .structs
                    .iter()
                    .find(|s| s.original_name == *iname)
                    .map(|s| ModelType::Struct(s.id));
            }
            None
        }
        UiType::Array(inner, _) => {
            resolve_existing_mty(prog, layout, mod_id, inner).map(|t| ModelType::Array(Box::new(t)))
        }
        _ => None,
    }
}

struct OwnershipTracker {
    mod_id: ModuleId,
    /// Variables referring to the model / Focus / Draft (`var_name -> Option<ModelType>`).
    model_roots: BTreeMap<String, Option<ModelType>>,
    /// Local variables holding a freshly constructed non-scalar object/array literal,
    /// mapped to the number of times they have been consumed into the model!
    fresh_non_scalar_uses: BTreeMap<String, usize>,
}

impl OwnershipTracker {
    fn new(mod_id: ModuleId, draft: Option<(String, Option<ModelType>)>) -> Self {
        let mut model_roots = BTreeMap::new();
        if let Some((n, t)) = draft {
            model_roots.insert(n, t);
        }
        Self {
            mod_id,
            model_roots,
            fresh_non_scalar_uses: BTreeMap::new(),
        }
    }

    fn with_vars(mod_id: ModuleId, vars: Vec<(String, Option<ModelType>)>) -> Self {
        let mut model_roots = BTreeMap::new();
        for (n, t) in vars {
            model_roots.insert(n, t);
        }
        Self {
            mod_id,
            model_roots,
            fresh_non_scalar_uses: BTreeMap::new(),
        }
    }

    fn is_model_expr(&self, expr: &UiExpr) -> bool {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => self.model_roots.contains_key(n),
            UiExpr::Member { object, .. } | UiExpr::Index { object, .. } => {
                self.is_model_expr(object)
            }
            _ => false,
        }
    }

    fn infer_model_expr_type(&self, layout: &ModelLayout, expr: &UiExpr) -> Option<ModelType> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => self.model_roots.get(n).cloned().flatten(),
            UiExpr::Member { object, prop, .. } => {
                let base = self.infer_model_expr_type(layout, object)?;
                layout.resolve_single_field(&base, prop)
            }
            UiExpr::Index { object, .. } => match self.infer_model_expr_type(layout, object)? {
                ModelType::Array(elem) => Some(*elem),
                _ => None,
            },
            _ => None,
        }
    }

    fn consume_rhs_into_model(
        &mut self,
        prog: &mut LinkedProgram,
        layout: &ModelLayout,
        rhs: &UiExpr,
    ) {
        let peeled = rhs.peel_parens();
        // `clone(x)` produces a fresh copy!
        if let UiExpr::Call { callee, .. } = peeled {
            if let Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Clone)) =
                prog.resolve_member_symbol(self.mod_id, callee)
            {
                return;
            }
            // Moving operations `arr.removeAt(i)`, `arr.pop()`, `arr.shift()` transfer ownership!
            if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                && self.is_model_expr(object)
                && matches!(prop.as_str(), "removeAt" | "pop" | "shift")
            {
                return;
            }
        }

        // Case 1: `const item = { ... }; d.a = item; d.b = item;` -> second use is `PUI110`!
        if let UiExpr::Ident(vname, sp) = peeled
            && let Some(count) = self.fresh_non_scalar_uses.get_mut(vname)
        {
            *count += 1;
            if *count >= 2 {
                let ui_sp = prog.span_of(self.mod_id, *sp);
                prog.diagnostics.push(
                    UiDiagnostic::error(
                        "PUI110",
                        ui_sp.clone(),
                        format!(
                            "Non-scalar object `{vname}` is assigned into the model more than once, breaking tree ownership."
                        ),
                        format!("Wrap the second use in `clone({vname})`."),
                    )
                    .with_fix(UiFixEdit {
                        description: "Clone the object to preserve unique tree ownership".to_owned(),
                        span: ui_sp,
                        replacement: format!("clone({vname})"),
                    }),
                );
            }
            return;
        }

        // Case 2: Assigning an existing non-scalar model subtree `d.a = d.b` without `clone(d.b)` or moving!
        if self.is_model_expr(peeled) {
            let is_non_scalar = self
                .infer_model_expr_type(layout, peeled)
                .is_none_or(|t| t.is_non_scalar_heap());
            if is_non_scalar {
                let sp = peeled.span();
                let ui_sp = prog.span_of(self.mod_id, sp);
                let src_slice = prog.modules[self.mod_id]
                    .ast
                    .source
                    .get(sp.start.byte_offset..sp.end.byte_offset)
                    .unwrap_or("value")
                    .to_owned();
                prog.diagnostics.push(
                    UiDiagnostic::error(
                        "PUI110",
                        ui_sp.clone(),
                        "Assigning an existing non-scalar model object to another location creates two parents in the linear tree.",
                        format!("Move it (e.g. `removeAt`/`pop`) or copy it explicitly with `clone({src_slice})`."),
                    )
                    .with_fix(UiFixEdit {
                        description: "Wrap with `clone(...)`".to_owned(),
                        span: ui_sp,
                        replacement: format!("clone({src_slice})"),
                    }),
                );
            }
            return;
        }

        // Recurse into object / array literal fields being placed into the model!
        match peeled {
            UiExpr::Object(props, _) => {
                for p in props {
                    if let UiObjProp::KeyVal { value, .. } = p {
                        self.consume_rhs_into_model(prog, layout, value);
                    }
                }
            }
            UiExpr::Array(elems, _) => {
                for el in elems {
                    if let UiArrayElem::Expr(e) = el {
                        self.consume_rhs_into_model(prog, layout, e);
                    }
                }
            }
            _ => {}
        }
    }

    fn check_stmts(&mut self, prog: &mut LinkedProgram, layout: &ModelLayout, stmts: &[UiStmt]) {
        for stmt in stmts {
            match stmt {
                UiStmt::Block(b, _) => self.check_stmts(prog, layout, b),
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let Some(init) = &d.init {
                            self.check_expr(prog, layout, init);
                            if let UiBindingPattern::Ident(vname, _) = &d.pattern {
                                let peeled = init.peel_parens();
                                if matches!(peeled, UiExpr::Object(..) | UiExpr::Array(..)) {
                                    self.fresh_non_scalar_uses.insert(vname.clone(), 0);
                                } else if self.is_model_expr(peeled) {
                                    let mty = self.infer_model_expr_type(layout, peeled);
                                    if mty.as_ref().is_none_or(ModelType::is_non_scalar_heap) {
                                        self.model_roots.insert(vname.clone(), mty);
                                    }
                                }
                            } else if let UiBindingPattern::Object(props, _) = &d.pattern
                                && self.is_model_expr(init)
                            {
                                let base_mty = self.infer_model_expr_type(layout, init);
                                for p in props {
                                    if let UiBindingPattern::Ident(bname, _) = &p.target {
                                        let sub = base_mty
                                            .as_ref()
                                            .and_then(|bt| layout.resolve_single_field(bt, &p.key));
                                        if sub.as_ref().is_none_or(ModelType::is_non_scalar_heap) {
                                            self.model_roots.insert(bname.clone(), sub);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                UiStmt::ForIn {
                    object, body, span, ..
                } => {
                    if self.is_model_expr(object) {
                        let ui_sp = prog.span_of(self.mod_id, *span);
                        prog.diagnostics.push(UiDiagnostic::error(
                            "PUI120",
                            ui_sp,
                            "`for...in` enumeration on a model struct inflates its `PackedStruct` layout.",
                            "Access known `interface` fields directly by name.",
                        ));
                    }
                    self.check_expr(prog, layout, object);
                    self.check_stmts(prog, layout, std::slice::from_ref(body));
                }
                UiStmt::ForOf {
                    binding,
                    iterable,
                    body,
                    ..
                } => {
                    self.check_expr(prog, layout, iterable);
                    if self.is_model_expr(iterable)
                        && let UiBindingPattern::Ident(bname, _) = binding
                    {
                        let elem_ty = match self.infer_model_expr_type(layout, iterable) {
                            Some(ModelType::Array(e)) => Some(*e),
                            _ => None,
                        };
                        self.model_roots.insert(bname.clone(), elem_ty);
                    }
                    self.check_stmts(prog, layout, std::slice::from_ref(body));
                }
                UiStmt::For {
                    init,
                    cond,
                    update,
                    body,
                    ..
                } => {
                    if let Some(fi) = init {
                        match &**fi {
                            UiForInit::Var { decls, .. } => {
                                for d in decls {
                                    if let Some(e) = &d.init {
                                        self.check_expr(prog, layout, e);
                                    }
                                }
                            }
                            UiForInit::Expr(e) => self.check_expr(prog, layout, e),
                        }
                    }
                    if let Some(c) = cond {
                        self.check_expr(prog, layout, c);
                    }
                    if let Some(u) = update {
                        self.check_expr(prog, layout, u);
                    }
                    self.check_stmts(prog, layout, std::slice::from_ref(body));
                }
                UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
                    self.check_expr(prog, layout, cond);
                    self.check_stmts(prog, layout, std::slice::from_ref(body));
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.check_expr(prog, layout, cond);
                    self.check_stmts(prog, layout, std::slice::from_ref(then_branch));
                    if let Some(el) = else_branch {
                        self.check_stmts(prog, layout, std::slice::from_ref(el));
                    }
                }
                UiStmt::Switch { disc, cases, .. } => {
                    self.check_expr(prog, layout, disc);
                    for c in cases {
                        if let Some(t) = &c.test {
                            self.check_expr(prog, layout, t);
                        }
                        self.check_stmts(prog, layout, &c.stmts);
                    }
                }
                UiStmt::Return(Some(e), _) => {
                    self.check_expr(prog, layout, e);
                    self.consume_rhs_into_model(prog, layout, e);
                }
                UiStmt::Expr(e, _) | UiStmt::Throw(e, _) => self.check_expr(prog, layout, e),
                _ => {}
            }
        }
    }

    fn check_expr(&mut self, prog: &mut LinkedProgram, layout: &ModelLayout, expr: &UiExpr) {
        match expr {
            UiExpr::Unary {
                op: UnaryOp::Delete,
                expr: inner,
                span,
            } => {
                if self.is_model_expr(inner) {
                    let ui_sp = prog.span_of(self.mod_id, *span);
                    prog.diagnostics.push(UiDiagnostic::error(
                        "PUI120",
                        ui_sp,
                        "`delete` on a model field destroys its `PackedStruct` layout.",
                        "Declare the field as `T | null` and assign `null` instead of deleting it.",
                    ));
                }
                self.check_expr(prog, layout, inner);
            }
            UiExpr::Assign {
                op, target, value, ..
            } => {
                self.check_expr(prog, layout, target);
                self.check_expr(prog, layout, value);
                if *op == AssignOp::Assign && self.is_model_expr(target) {
                    self.consume_rhs_into_model(prog, layout, value);
                }
            }
            UiExpr::New {
                callee, args, span, ..
            } => {
                if let UiExpr::Ident(cname, _) = callee.peel_parens()
                    && cname == "Proxy"
                    && args.iter().any(|a| match a {
                        UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => self.is_model_expr(e),
                    })
                {
                    let ui_sp = prog.span_of(self.mod_id, *span);
                    prog.diagnostics.push(UiDiagnostic::error(
                        "PUI120",
                        ui_sp,
                        "Wrapping a model object in `new Proxy(...)` inflates and marks it permanently shared.",
                        "Use `Focus<T>` slices in views and `Draft<T>` in `tx(...)` transactions.",
                    ));
                }
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.check_expr(prog, layout, e);
                    }
                }
            }
            UiExpr::Call {
                callee, args, span, ..
            } => {
                // Check `JSON.stringify(model)` and `Object.keys/values/entries/freeze/assign(model)` (`PUI120`)
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens() {
                    if let UiExpr::Ident(obj_name, _) = object.peel_parens() {
                        let first_is_model = args.first().is_some_and(|a| match a {
                            UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => {
                                self.is_model_expr(e)
                                    && self
                                        .infer_model_expr_type(layout, e)
                                        .is_none_or(|t| t.is_non_scalar_heap())
                            }
                        });
                        if obj_name == "JSON" && prop == "stringify" && first_is_model {
                            let ui_sp = prog.span_of(self.mod_id, *span);
                            prog.diagnostics.push(UiDiagnostic::error(
                                "PUI120",
                                ui_sp,
                                "`JSON.stringify` on a model object inflates its `PackedStruct` layout and marks it shared.",
                                "Use `encode(x)` from `\"perceus-ui\"` instead of `JSON.stringify(x)`.",
                            ));
                        } else if obj_name == "Object"
                            && matches!(
                                prop.as_str(),
                                "keys"
                                    | "values"
                                    | "entries"
                                    | "freeze"
                                    | "seal"
                                    | "assign"
                                    | "getOwnPropertyNames"
                                    | "defineProperty"
                            )
                            && first_is_model
                        {
                            let ui_sp = prog.span_of(self.mod_id, *span);
                            prog.diagnostics.push(UiDiagnostic::error(
                                "PUI120",
                                ui_sp,
                                format!(
                                    "`Object.{prop}(...)` on a model object destroys its `PackedStruct` layout or unique ownership."
                                ),
                                "Read `interface` fields directly or serialize with `encode(...)`.",
                            ));
                        }
                    }

                    // Check `d.items.push(x)` / `unshift(x)` / `insert(i, x)` for `PUI110`!
                    if self.is_model_expr(object) {
                        match prop.as_str() {
                            "push" | "unshift" => {
                                for a in args {
                                    if let UiCallArg::Expr(e) = a {
                                        self.consume_rhs_into_model(prog, layout, e);
                                    }
                                }
                            }
                            "insert" => {
                                if let Some(UiCallArg::Expr(e)) = args.get(1) {
                                    self.consume_rhs_into_model(prog, layout, e);
                                }
                            }
                            "splice" => {
                                for a in args.iter().skip(2) {
                                    if let UiCallArg::Expr(e) = a {
                                        self.consume_rhs_into_model(prog, layout, e);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                self.check_expr(prog, layout, callee);
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.check_expr(prog, layout, e);
                    }
                }
            }
            UiExpr::Paren(e, _)
            | UiExpr::NonNull(e, _)
            | UiExpr::TypeAs { expr: e, .. }
            | UiExpr::Unary { expr: e, .. }
            | UiExpr::Update { expr: e, .. }
            | UiExpr::Member { object: e, .. } => self.check_expr(prog, layout, e),
            UiExpr::Index { object, index, .. } => {
                self.check_expr(prog, layout, object);
                self.check_expr(prog, layout, index);
            }
            UiExpr::Binary { left, right, .. } => {
                self.check_expr(prog, layout, left);
                self.check_expr(prog, layout, right);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.check_expr(prog, layout, cond);
                self.check_expr(prog, layout, then_expr);
                self.check_expr(prog, layout, else_expr);
            }
            UiExpr::Array(elems, _) => {
                for el in elems {
                    if let UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) = el {
                        self.check_expr(prog, layout, e);
                    }
                }
            }
            UiExpr::Object(props, _) => {
                for p in props {
                    if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } =
                        p
                    {
                        self.check_expr(prog, layout, value);
                    }
                }
            }
            UiExpr::Template { parts, .. } => {
                for (e, _) in parts {
                    self.check_expr(prog, layout, e);
                }
            }
            UiExpr::Arrow { params, body, .. } => {
                let saved = self.model_roots.clone();
                for p in params {
                    if let Some(pn) = p.ident_name() {
                        self.model_roots.insert(pn.to_owned(), None);
                    }
                }
                match body {
                    UiArrowBody::Expr(e) => self.check_expr(prog, layout, e),
                    UiArrowBody::Block(b) => self.check_stmts(prog, layout, b),
                }
                self.model_roots = saved;
            }
            UiExpr::Jsx(j) => self.check_jsx(prog, layout, j),
            _ => {}
        }
    }

    fn check_jsx(&mut self, prog: &mut LinkedProgram, layout: &ModelLayout, node: &UiJsxNode) {
        for attr in &node.attrs {
            match attr {
                UiJsxAttr::Named {
                    value: UiJsxAttrValue::Expr(e, _),
                    ..
                }
                | UiJsxAttr::Spread { expr: e, .. } => self.check_expr(prog, layout, e),
                UiJsxAttr::Named {
                    value: UiJsxAttrValue::Jsx(j),
                    ..
                } => self.check_jsx(prog, layout, j),
                _ => {}
            }
        }
        for ch in &node.children {
            match ch {
                UiJsxChild::Element(el) => self.check_jsx(prog, layout, el),
                UiJsxChild::Expr { expr, .. } => self.check_expr(prog, layout, expr),
                UiJsxChild::Text(..) => {}
            }
        }
    }
}

// ---- Deterministic Codecs & Unified TypeScript Schema Emission ----

/// Emit all unified `interface __PuiS_*` declarations + pure-borrowing `__pui_encode_*` /
/// `__pui_decode_*` / `__pui_clone_*` functions!
#[must_use]
pub fn emit_schemas_and_codecs_ts(layout: &ModelLayout) -> String {
    let mut out = String::new();

    // 1. Emit every `ModelStruct` as a concrete non-optional TypeScript `interface`
    // in topological post-order (dependencies BEFORE dependents!) and exact field order
    // so `quickjs-oxide`'s single-pass `typescript.rs` registers every nested `TsFieldType::Nested`
    // and `TsFieldType::NestedArray` schema!
    let mut visited = vec![false; layout.structs.len()];
    let mut topo_order = Vec::with_capacity(layout.structs.len());
    fn visit_struct_topo(
        sid: ModelStructId,
        structs: &[ModelStruct],
        visited: &mut [bool],
        order: &mut Vec<ModelStructId>,
    ) {
        if visited[sid] {
            return;
        }
        visited[sid] = true;
        fn visit_ty(
            ty: &ModelType,
            structs: &[ModelStruct],
            visited: &mut [bool],
            order: &mut Vec<ModelStructId>,
        ) {
            match ty {
                ModelType::Struct(csid) => visit_struct_topo(*csid, structs, visited, order),
                ModelType::Array(inner) | ModelType::Nullable(inner) => {
                    visit_ty(inner, structs, visited, order);
                }
                ModelType::DiscriminatedUnion { variants, .. } => {
                    for (_, vsid) in variants {
                        visit_struct_topo(*vsid, structs, visited, order);
                    }
                }
                ModelType::Number
                | ModelType::Boolean
                | ModelType::String
                | ModelType::StringEnum(_) => {}
            }
        }
        for f in &structs[sid].fields {
            visit_ty(&f.ty, structs, visited, order);
        }
        order.push(sid);
    }
    for sid in 0..layout.structs.len() {
        visit_struct_topo(sid, &layout.structs, &mut visited, &mut topo_order);
    }
    for sid in topo_order {
        let st = &layout.structs[sid];
        out.push_str("interface ");
        out.push_str(&st.ts_name);
        out.push_str(" { ");
        for f in &st.fields {
            out.push_str(&f.name);
            out.push_str(": ");
            out.push_str(&f.ty.ts_type_str(&layout.structs));
            out.push_str("; ");
        }
        out.push_str("}\n");
    }

    // Note: `__pui_esc_str(s)` is emitted once in `codegen::emit_runtime_kernel` right before
    // `emit_schemas_and_codecs_ts(layout)`, avoiding duplicate strict lexical declarations.

    // Collect transitive closure of all types needing encode/decode/clone functions
    let mut all_types: BTreeSet<ModelType> = BTreeSet::new();
    for st in &layout.structs {
        collect_all_subtypes(&ModelType::Struct(st.id), &layout.structs, &mut all_types);
    }
    for ct in &layout.codec_types {
        collect_all_subtypes(ct, &layout.structs, &mut all_types);
    }

    for ty in &all_types {
        if matches!(
            ty,
            ModelType::Number | ModelType::Boolean | ModelType::String | ModelType::StringEnum(_)
        ) {
            continue;
        }
        let slug = ty.codec_slug(&layout.structs);
        let ts_ty = ty.ts_type_str(&layout.structs);

        // Encode function: pure read-only borrow!
        out.push_str(&format!(
            "function __pui_enc_{slug}(v: {ts_ty}): string {{\n"
        ));
        match ty {
            ModelType::Struct(sid) => {
                out.push_str("  if (v === null) return \"null\";\n");
                let fields = &layout.structs[*sid].fields;
                if fields.is_empty() {
                    out.push_str("  return \"{}\";\n");
                } else {
                    out.push_str("  let s = \"{\";\n");
                    for (i, f) in fields.iter().enumerate() {
                        let prefix = if i == 0 {
                            format!("\"{}\":", f.name)
                        } else {
                            format!(",\"{}\":", f.name)
                        };
                        let val_expr =
                            inline_encode_expr(&format!("v.{}", f.name), &f.ty, &layout.structs);
                        out.push_str(&format!("  s = s + '{prefix}' + ({val_expr});\n"));
                    }
                    out.push_str("  return s + \"}\";\n");
                }
            }
            ModelType::Array(elem) => {
                out.push_str("  let s = \"[\";\n");
                out.push_str("  const n = v.length;\n");
                out.push_str("  for (let i = 0; i < n; i++) {\n");
                out.push_str("    if (i > 0) s = s + \",\";\n");
                let elem_enc = inline_encode_expr("v[i]", elem, &layout.structs);
                out.push_str(&format!("    s = s + ({elem_enc});\n"));
                out.push_str("  }\n");
                out.push_str("  return s + \"]\";\n");
            }
            ModelType::DiscriminatedUnion {
                tag_field,
                variants,
            } => {
                for (i, (tag_val, sid)) in variants.iter().enumerate() {
                    let vslug = ModelType::Struct(*sid).codec_slug(&layout.structs);
                    let vts = &layout.structs[*sid].ts_name;
                    let cond = if tag_val == "true" || tag_val == "false" {
                        format!("(v as any).{tag_field} === {tag_val}")
                    } else {
                        format!("(v as any).{tag_field} === \"{tag_val}\"")
                    };
                    if i + 1 < variants.len() {
                        out.push_str(&format!(
                            "  if ({cond}) return __pui_enc_{vslug}(v as {vts});\n"
                        ));
                    } else {
                        out.push_str(&format!("  return __pui_enc_{vslug}(v as {vts});\n"));
                    }
                }
            }
            ModelType::Nullable(inner) => {
                let inner_enc = inline_encode_expr("v", inner, &layout.structs);
                out.push_str(&format!(
                    "  return v === null ? \"null\" : ({inner_enc});\n"
                ));
            }
            _ => unreachable!(),
        }
        out.push_str("}\n");

        // Rehydrating decoder from parsed raw value -> fresh `NewPackedStruct` in exact field order!
        out.push_str(&format!(
            "function __pui_rehydrate_{slug}(r: any): {ts_ty} {{\n"
        ));
        match ty {
            ModelType::Struct(sid) => {
                out.push_str("  return { ");
                for (i, f) in layout.structs[*sid].fields.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let rhs =
                        inline_rehydrate_expr(&format!("r.{}", f.name), &f.ty, &layout.structs);
                    out.push_str(&format!("{}: {}", f.name, rhs));
                }
                out.push_str(" };\n");
            }
            ModelType::Array(elem) => {
                let elem_ts = elem.ts_type_str(&layout.structs);
                out.push_str(&format!("  const out: {elem_ts}[] = [];\n"));
                out.push_str("  if (r) {\n");
                out.push_str("    for (let i = 0; i < r.length; i++) {\n");
                let er = inline_rehydrate_expr("r[i]", elem, &layout.structs);
                out.push_str(&format!("      out.push({er});\n"));
                out.push_str("    }\n");
                out.push_str("  }\n");
                out.push_str("  return out;\n");
            }
            ModelType::DiscriminatedUnion {
                tag_field,
                variants,
            } => {
                for (i, (tag_val, sid)) in variants.iter().enumerate() {
                    let vslug = ModelType::Struct(*sid).codec_slug(&layout.structs);
                    let cond = if tag_val == "true" || tag_val == "false" {
                        format!("r.{tag_field} === {tag_val}")
                    } else {
                        format!("r.{tag_field} === \"{tag_val}\"")
                    };
                    if i + 1 < variants.len() {
                        out.push_str(&format!(
                            "  if ({cond}) return __pui_rehydrate_{vslug}(r);\n"
                        ));
                    } else {
                        out.push_str(&format!("  return __pui_rehydrate_{vslug}(r);\n"));
                    }
                }
            }
            ModelType::Nullable(inner) => {
                let ir = inline_rehydrate_expr("r", inner, &layout.structs);
                out.push_str(&format!(
                    "  return r === null || r === undefined ? null : ({ir});\n"
                ));
            }
            _ => unreachable!(),
        }
        out.push_str("}\n");

        out.push_str(&format!(
            "function __pui_dec_{slug}(text: string): {ts_ty} {{\n  return __pui_rehydrate_{slug}(JSON.parse(text));\n}}\n"
        ));

        // Pure-borrowing deep `clone` producing fresh `NewPackedStruct`s with `rc == 1`!
        out.push_str(&format!(
            "function __pui_clone_{slug}(v: {ts_ty}): {ts_ty} {{\n"
        ));
        match ty {
            ModelType::Struct(sid) => {
                out.push_str("  return { ");
                for (i, f) in layout.structs[*sid].fields.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let rhs = inline_clone_expr(&format!("v.{}", f.name), &f.ty, &layout.structs);
                    out.push_str(&format!("{}: {}", f.name, rhs));
                }
                out.push_str(" };\n");
            }
            ModelType::Array(elem) => {
                let elem_ts = elem.ts_type_str(&layout.structs);
                out.push_str(&format!("  const out: {elem_ts}[] = [];\n"));
                out.push_str("  const n = v.length;\n");
                out.push_str("  for (let i = 0; i < n; i++) {\n");
                let ec = inline_clone_expr("v[i]", elem, &layout.structs);
                out.push_str(&format!("    out.push({ec});\n"));
                out.push_str("  }\n");
                out.push_str("  return out;\n");
            }
            ModelType::DiscriminatedUnion {
                tag_field,
                variants,
            } => {
                for (i, (tag_val, sid)) in variants.iter().enumerate() {
                    let vslug = ModelType::Struct(*sid).codec_slug(&layout.structs);
                    let vts = &layout.structs[*sid].ts_name;
                    let cond = if tag_val == "true" || tag_val == "false" {
                        format!("(v as any).{tag_field} === {tag_val}")
                    } else {
                        format!("(v as any).{tag_field} === \"{tag_val}\"")
                    };
                    if i + 1 < variants.len() {
                        out.push_str(&format!(
                            "  if ({cond}) return __pui_clone_{vslug}(v as {vts});\n"
                        ));
                    } else {
                        out.push_str(&format!("  return __pui_clone_{vslug}(v as {vts});\n"));
                    }
                }
            }
            ModelType::Nullable(inner) => {
                let ic = inline_clone_expr("v", inner, &layout.structs);
                out.push_str(&format!("  return v === null ? null : ({ic});\n"));
            }
            _ => unreachable!(),
        }
        out.push_str("}\n");
    }

    out
}

fn collect_all_subtypes(ty: &ModelType, structs: &[ModelStruct], out: &mut BTreeSet<ModelType>) {
    if !out.insert(ty.clone()) {
        return;
    }
    match ty {
        ModelType::Struct(sid) => {
            for f in &structs[*sid].fields {
                collect_all_subtypes(&f.ty, structs, out);
            }
        }
        ModelType::Array(inner) | ModelType::Nullable(inner) => {
            collect_all_subtypes(inner, structs, out);
        }
        ModelType::DiscriminatedUnion { variants, .. } => {
            for (_, sid) in variants {
                collect_all_subtypes(&ModelType::Struct(*sid), structs, out);
            }
        }
        _ => {}
    }
}

#[must_use]
pub fn inline_encode_expr(access: &str, ty: &ModelType, structs: &[ModelStruct]) -> String {
    match ty {
        ModelType::Number => format!("(\"\" + ({access}))"),
        ModelType::Boolean => format!("(({access}) ? \"true\" : \"false\")"),
        ModelType::String | ModelType::StringEnum(_) => format!("__pui_esc_str({access})"),
        other => format!("__pui_enc_{}({access})", other.codec_slug(structs)),
    }
}

fn inline_rehydrate_expr(access: &str, ty: &ModelType, structs: &[ModelStruct]) -> String {
    match ty {
        ModelType::Number => format!("(+({access}))"),
        ModelType::Boolean => format!("(!!({access}))"),
        ModelType::String | ModelType::StringEnum(_) => format!("(\"\" + ({access}))"),
        other => format!("__pui_rehydrate_{}({access})", other.codec_slug(structs)),
    }
}

#[must_use]
pub fn inline_clone_expr(access: &str, ty: &ModelType, structs: &[ModelStruct]) -> String {
    match ty {
        ModelType::Number | ModelType::Boolean | ModelType::String | ModelType::StringEnum(_) => {
            access.to_owned()
        }
        other => format!("__pui_clone_{}({access})", other.codec_slug(structs)),
    }
}
