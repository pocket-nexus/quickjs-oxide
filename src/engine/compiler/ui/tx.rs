//! Transaction validation (`PUI2xx`, `PUI601`, `PUI620`), flat-record argument
//! flattening, Perceus-qualified functional-in-place lowering, oversized function
//! splitting (`PUI802`), and dense `step(model)` dispatch generation
//! (`docs/perceus-ui/programming-model.md#4-transactions`,
//! `docs/perceus-ui/implementation.md#25-transactions`).
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::ast::{
    AssignOp, UiArrayElem, UiArrowBody, UiBindingPattern, UiCallArg, UiExpr, UiForInit, UiObjProp,
    UiStmt, UnaryOp, UpdateOp, VarDeclKind,
};
use crate::engine::compiler::ui::diag::UiDiagnostic;
use crate::engine::compiler::ui::dirty::{DirtyAllocation, DirtyMask};
use crate::engine::compiler::ui::model::{
    FlatArgShape, FlatScalarKind, ModelLayout, ModelStructId, ModelType, classify_flat_arg_type,
    inline_clone_expr, inline_encode_expr,
};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, PortMemberKind, ResolvedSymbol,
};
use crate::engine::compiler::ui::summary::{
    ModelPath, ProgramSummaries, is_impure_global_call, resolve_tx_slice_type,
};

/// Statement count per chunk before automatic linear statement-boundary splitting (`C3`).
const TX_SPLIT_STMT_THRESHOLD: usize = 40;
/// Maximum expression AST depth in a single unsplittable statement before `PUI802`.
const MAX_UNSPLITTABLE_EXPR_NODES: usize = 600;

/// One flattened scalar argument slot in the message queue.
#[derive(Clone, Debug)]
pub struct FlattenedQueueParam {
    pub param_name: String,
    pub ts_type: &'static str,
    pub is_string: bool,
    /// `Some((orig_param_name, field_name))` when flattened from a flat record; `None` for direct scalar.
    pub record_origin: Option<(String, String)>,
}

/// Compile-time lens descriptor connecting a root `Model` to a `Draft<S>` target slice.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LensKind {
    /// Whole root `Model` (`lens_id = 0`).
    Root,
    /// Static struct field path from root `Model`, e.g. `m.clock` or `m.audio.eq`.
    StructPath(Vec<String>),
    /// Element of an array path on root `Model`, e.g. `m.items[row]` keyed by `key_field` (or index if `None`).
    ArrayRow {
        array_path: Vec<String>,
        elem_type: ModelType,
        key_field: Option<(String, bool)>, // `(field_name, is_string_key)`
        dirty_list_slot: usize,
    },
}

#[derive(Clone, Debug)]
pub struct CompiledLens {
    pub lens_id: u16,
    pub kind: LensKind,
    pub target_type: ModelType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyingArrayOpRecord {
    pub tx_name: String,
    pub operation: String,
    pub file: String,
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitFunctionRecord {
    pub original_name: String,
    pub part_count: usize,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct CompiledTxInfo {
    pub tx_id: u16,
    pub name: String,
    pub fn_name: String,
    pub slice_type: ModelType,
    pub flat_params: Vec<FlattenedQueueParam>,
    pub shapes_emitted: Vec<String>,
    pub write_paths: Vec<String>,
}

/// Output of the transaction & step compiler.
#[derive(Clone, Debug)]
pub struct CompiledTransactions {
    pub ts_code: String,
    pub txs: Vec<CompiledTxInfo>,
    pub lenses: Vec<CompiledLens>,
    pub copying_array_ops: Vec<CopyingArrayOpRecord>,
    pub split_functions: Vec<SplitFunctionRecord>,
    /// `(generated_fn_name, orig_module_id, orig_span, expected_unique)` for `PUI801` verification!
    pub ownership_obligations: Vec<(String, ModuleId, Span, bool)>,
}

/// Compile all reachable transactions, helper functions, `init()`, and the dense `__pui_step` dispatcher.
pub fn compile_transactions(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    strict_mode: bool,
    allowed_capabilities: Option<&BTreeSet<String>>,
) -> CompiledTransactions {
    let mut ctx = TxCompiler {
        prog,
        layout,
        summaries,
        dirty,
        strict_mode,
        allowed_capabilities,
        helper_defs: String::new(),
        tx_defs: String::new(),
        next_helper_uid: 0,
        lenses: Vec::new(),
        lens_map: BTreeMap::new(),
        dirty_list_slots: BTreeMap::new(),
        tx_infos: Vec::new(),
        copying_array_ops: Vec::new(),
        split_functions: Vec::new(),
        ownership_obligations: Vec::new(),
        request_callbacks: Vec::new(),
    };

    if let Some(rt) = layout.root_type.clone() {
        ctx.ensure_lens(LensKind::Root, rt);
    }

    // Pre-register dirty list slots for every array field on root `Model`
    if let Some(root_sid) = layout.root_struct {
        let mut arr_chains = Vec::new();
        collect_array_field_chains(&layout.structs, root_sid, &mut Vec::new(), &mut arr_chains);
        for (chain, elem_ty) in arr_chains {
            let slot = ctx.dirty_list_slots.len();
            ctx.dirty_list_slots.insert(chain.clone(), slot);
            let key_field = infer_default_key_field(layout, &elem_ty);
            ctx.ensure_lens(
                LensKind::ArrayRow {
                    array_path: chain.clone(),
                    elem_type: elem_ty.clone(),
                    key_field,
                    dirty_list_slot: slot,
                },
                elem_ty.clone(),
            );
            if let ModelType::Struct(esid) = &elem_ty {
                for sf in &layout.structs[*esid].fields {
                    let kf = match sf.ty {
                        ModelType::Number => Some((sf.name.clone(), false)),
                        ModelType::String | ModelType::StringEnum(_) => {
                            Some((sf.name.clone(), true))
                        }
                        _ => None,
                    };
                    if kf.is_some() {
                        ctx.ensure_lens(
                            LensKind::ArrayRow {
                                array_path: chain.clone(),
                                elem_type: elem_ty.clone(),
                                key_field: kf,
                                dirty_list_slot: slot,
                            },
                            elem_ty.clone(),
                        );
                    }
                }
            }
            ctx.ensure_lens(
                LensKind::ArrayRow {
                    array_path: chain,
                    elem_type: elem_ty.clone(),
                    key_field: None,
                    dirty_list_slot: slot,
                },
                elem_ty,
            );
        }
    }

    // Emit pure/model helpers & `init()` with `PackedStruct` key reordering!
    // `__pui_id` returns its argument in `STATE_SAFE` (preserving `0xFFFF` `PackedStruct` tags!)
    // so pre-evaluated temporaries passed as extra arguments to `CallPerceus` / `ReuseSpreadLit`
    // are never marked `STATE_MAYBE_UNIQUE` (`UnescapedUnique`).
    let mut init_code = String::from("function __pui_id(x: any): any { return x; }\n");
    ctx.emit_helpers_and_init(&mut init_code);

    // Compile each reachable transaction
    let reachable_txs: Vec<usize> = ctx.prog.reachable_txs.iter().copied().collect();
    for tid in reachable_txs {
        ctx.compile_one_tx(tid);
    }

    // Generate dense `__pui_step(model: Model): Model` dispatcher and request delivery router
    let step_code = ctx.emit_step_and_deliver();

    let mut ts_code = String::new();
    ts_code.push_str(&init_code);
    ts_code.push('\n');
    ts_code.push_str(&ctx.helper_defs);
    ts_code.push('\n');
    ts_code.push_str(&ctx.tx_defs);
    ts_code.push('\n');
    ts_code.push_str(&step_code);

    CompiledTransactions {
        ts_code,
        txs: ctx.tx_infos,
        lenses: ctx.lenses,
        copying_array_ops: ctx.copying_array_ops,
        split_functions: ctx.split_functions,
        ownership_obligations: ctx.ownership_obligations,
    }
}

fn collect_array_field_chains(
    structs: &[crate::engine::compiler::ui::model::ModelStruct],
    sid: ModelStructId,
    prefix: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, ModelType)>,
) {
    if prefix.len() > 6 {
        return;
    }
    for f in &structs[sid].fields {
        prefix.push(f.name.clone());
        match &f.ty {
            ModelType::Array(elem) => out.push((prefix.clone(), (**elem).clone())),
            ModelType::Struct(csid) => collect_array_field_chains(structs, *csid, prefix, out),
            _ => {}
        }
        prefix.pop();
    }
}

pub fn infer_default_key_field(
    layout: &ModelLayout,
    elem_ty: &ModelType,
) -> Option<(String, bool)> {
    if let ModelType::Struct(sid) = elem_ty {
        let fields = &layout.structs[*sid].fields;
        for preferred in ["id", "key", "uid", "name"] {
            if let Some(f) = fields.iter().find(|f| f.name == preferred) {
                match f.ty {
                    ModelType::Number => return Some((f.name.clone(), false)),
                    ModelType::String | ModelType::StringEnum(_) => {
                        return Some((f.name.clone(), true));
                    }
                    _ => {}
                }
            }
        }
        for f in fields {
            match f.ty {
                ModelType::Number => return Some((f.name.clone(), false)),
                ModelType::String | ModelType::StringEnum(_) => {
                    return Some((f.name.clone(), true));
                }
                _ => {}
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
struct RequestCallbackDescriptor {
    cb_id: u16,
    target_tx_id: usize,
    /// `Some(fields)` if `Result<T, E>` flat record (`(ok, value | value.<f>, error)`), `None` if direct scalar result.
    result_record_fields: Option<Vec<(String, FlatScalarKind)>>,
}

struct TxCompiler<'a> {
    prog: &'a mut LinkedProgram,
    layout: &'a ModelLayout,
    summaries: &'a ProgramSummaries,
    dirty: &'a DirtyAllocation,
    strict_mode: bool,
    allowed_capabilities: Option<&'a BTreeSet<String>>,
    helper_defs: String,
    tx_defs: String,
    next_helper_uid: usize,
    lenses: Vec<CompiledLens>,
    lens_map: BTreeMap<LensKind, u16>,
    pub dirty_list_slots: BTreeMap<Vec<String>, usize>,
    tx_infos: Vec<CompiledTxInfo>,
    copying_array_ops: Vec<CopyingArrayOpRecord>,
    split_functions: Vec<SplitFunctionRecord>,
    ownership_obligations: Vec<(String, ModuleId, Span, bool)>,
    request_callbacks: Vec<RequestCallbackDescriptor>,
}

impl<'a> TxCompiler<'a> {
    pub fn ensure_lens(&mut self, kind: LensKind, target_type: ModelType) -> u16 {
        if let Some(&id) = self.lens_map.get(&kind) {
            return id;
        }
        let id = self.lenses.len() as u16;
        self.lens_map.insert(kind.clone(), id);
        self.lenses.push(CompiledLens {
            lens_id: id,
            kind,
            target_type,
        });
        id
    }

    fn fresh_uid(&mut self) -> usize {
        let id = self.next_helper_uid;
        self.next_helper_uid += 1;
        id
    }

    fn emit_root_write_dirty(
        &self,
        tid: usize,
        paths: &[ModelPath],
        out: &mut String,
        indent: usize,
    ) {
        if self.summaries.txs.get(tid).is_none_or(|s| s.domain_id != 0) {
            return;
        }
        let mut mask = self.dirty.domains[0].write_mask_for(paths);
        if let Some(unc) = self.dirty.tx_unconditional_masks.get(tid) {
            for (w, &ub) in unc.words.iter().enumerate() {
                if let Some(mw) = mask.words.get_mut(w) {
                    *mw &= !ub;
                }
            }
        }
        emit_set_dirty_words(out, 0, &mask, indent);
    }

    fn emit_helpers_and_init(&mut self, out: &mut String) {
        // Emit top-level `const` tables / primitives first
        let const_ids: Vec<usize> = self.prog.reachable_consts.iter().copied().collect();
        for cid in const_ids {
            let mod_id = self.prog.consts[cid].module_id;
            let init = self.prog.consts[cid].init.clone();
            // Skip `defineApp(...)` wrapper constant itself
            if let UiExpr::Call { callee, .. } = init.peel_parens()
                && matches!(
                    self.prog.resolve_member_symbol(mod_id, callee),
                    Some(ResolvedSymbol::Intrinsic(IntrinsicKind::DefineApp))
                )
            {
                continue;
            }
            let mangled = self.prog.consts[cid].mangled_name.clone();
            let expr_ts = emit_general_expr(
                self.prog,
                self.layout,
                mod_id,
                &init,
                None,
                &BTreeMap::new(),
            );
            out.push_str(&format!("const {mangled} = {expr_ts};\n"));
        }

        // Emit numeric workspace buffers (`export const spectrum = buffer(Float32Array, 64)`)
        for buf in &self.prog.buffers {
            out.push_str(&format!(
                "const {} = new {}({});\n",
                buf.mangled_name,
                buf.elem_kind.ctor_name(),
                buf.length
            ));
        }

        // Emit reachable pure helpers (including `init`, `onError`, `migrate`, excluding `subscriptions` which `view.rs` lowers!)
        let sub_hid = self
            .prog
            .app
            .as_ref()
            .and_then(|a| match a.subscriptions_sym {
                Some(ResolvedSymbol::Helper(h)) => Some(h),
                _ => None,
            });
        let init_hid = self.prog.app.as_ref().and_then(|a| match a.init_sym {
            ResolvedSymbol::Helper(h) => Some(h),
            _ => None,
        });

        let helper_ids: Vec<usize> = self.prog.reachable_helpers.iter().copied().collect();
        for hid in helper_ids {
            if Some(hid) == sub_hid {
                continue;
            }
            let h = self.prog.helpers[hid].clone();
            if self.prog.modules[h.module_id]
                .logical_path
                .ends_with("perceus-ui/nav.tsx")
                && matches!(
                    h.local_name.as_str(),
                    "push" | "pop" | "replace" | "resetTo" | "top"
                )
            {
                continue;
            }
            let is_init = Some(hid) == init_hid;
            let expected_ret = if is_init {
                self.layout.root_type.clone()
            } else {
                h.ret_ty.as_ref().and_then(|rt| match rt {
                    crate::engine::compiler::ui::ast::UiType::Ref { name, .. } => self
                        .layout
                        .structs
                        .iter()
                        .find(|s| s.original_name == *name)
                        .map(|s| ModelType::Struct(s.id)),
                    _ => None,
                })
            };
            let ret_annot = match &expected_ret {
                Some(mty) => format!(": {}", mty.ts_type_str(&self.layout.structs)),
                None => String::new(),
            };

            let mut params_ts = Vec::new();
            let mut has_focus_param0 = false;
            for (p_idx, p) in h.params.iter().enumerate() {
                let pname = p.ident_name().unwrap_or("_p");
                let p_annot =
                    p.ty.as_ref()
                        .and_then(crate::engine::compiler::ui::model::unwrap_focus_or_draft)
                        .and_then(|ut| match ut {
                            crate::engine::compiler::ui::ast::UiType::Ref { name, .. } => self
                                .layout
                                .structs
                                .iter()
                                .find(|s| s.original_name == *name)
                                .map(|s| s.ts_name.clone()),
                            crate::engine::compiler::ui::ast::UiType::Number(_) => {
                                Some("number".to_owned())
                            }
                            crate::engine::compiler::ui::ast::UiType::Boolean(_) => {
                                Some("boolean".to_owned())
                            }
                            crate::engine::compiler::ui::ast::UiType::String(_) => {
                                Some("string".to_owned())
                            }
                            _ => None,
                        });
                if p_idx == 0 && p_annot.as_ref().is_some_and(|a| a.starts_with("__Pui")) {
                    has_focus_param0 = true;
                }
                match p_annot {
                    Some(a) => params_ts.push(format!("{pname}: {a}")),
                    None => params_ts.push(pname.to_owned()),
                }
            }

            out.push_str(&format!(
                "function {}({}){ret_annot} {{\n",
                h.mangled_name,
                params_ts.join(", ")
            ));
            for st in &h.body {
                out.push_str(&emit_general_stmt(
                    self.prog,
                    self.layout,
                    h.module_id,
                    st,
                    expected_ret.as_ref(),
                    &BTreeMap::new(),
                    2,
                ));
            }
            out.push_str("}\n");

            if has_focus_param0 && !is_init {
                self.ownership_obligations.push((
                    h.mangled_name.clone(),
                    h.module_id,
                    h.span,
                    false,
                ));
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn compile_one_tx(&mut self, tid: usize) {
        let tx = self.prog.txs[tid].clone();
        let mod_id = tx.module_id;

        // 1. Validate `PUI220` & flatten arguments into scalar queue parameters!
        let mut flat_params: Vec<FlattenedQueueParam> = Vec::new();
        let mut record_rewrites: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

        for arg_p in &tx.arg_params {
            let pname = arg_p.ident_name().unwrap_or("_arg").to_owned();
            let Some(pty) = &arg_p.ty else {
                let ui_sp = self.prog.span_of(mod_id, arg_p.span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI220",
                    ui_sp,
                    format!("Transaction argument `{pname}` must have an explicit scalar, string, or flat-record type."),
                    "Annotate the parameter as `number`, `boolean`, `string`, or a flat record of scalars/strings.",
                ));
                continue;
            };
            let Some(shape) = classify_flat_arg_type(self.prog, mod_id, pty) else {
                let ui_sp = self.prog.span_of(mod_id, arg_p.span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI220",
                    ui_sp,
                    format!(
                        "Transaction argument `{pname}` is not a scalar, string, or flat record of scalars/strings."
                    ),
                    "Pass numbers, booleans, strings, or a flat record; pass nested structures or arrays as encoded text and call `decode<T>(text)` inside the transaction.",
                ));
                continue;
            };

            match shape {
                FlatArgShape::Number => flat_params.push(FlattenedQueueParam {
                    param_name: pname,
                    ts_type: "number",
                    is_string: false,
                    record_origin: None,
                }),
                FlatArgShape::Boolean => flat_params.push(FlattenedQueueParam {
                    param_name: pname,
                    ts_type: "boolean",
                    is_string: false,
                    record_origin: None,
                }),
                FlatArgShape::String => flat_params.push(FlattenedQueueParam {
                    param_name: pname,
                    ts_type: "string",
                    is_string: true,
                    record_origin: None,
                }),
                FlatArgShape::Record(fields) => {
                    let mut fmap = BTreeMap::new();
                    for (fname, fkind) in fields {
                        let flat_name = format!("{pname}__{}", sanitize_ident(&fname));
                        let (ts_type, is_string) = match fkind {
                            FlatScalarKind::Number | FlatScalarKind::NullableNumber => {
                                ("number", false)
                            }
                            FlatScalarKind::Boolean => ("boolean", false),
                            FlatScalarKind::String => ("string", true),
                            FlatScalarKind::NullableString => ("string | null", true),
                        };
                        fmap.insert(fname.clone(), flat_name.clone());
                        flat_params.push(FlattenedQueueParam {
                            param_name: flat_name,
                            ts_type,
                            is_string,
                            record_origin: Some((pname.clone(), fname)),
                        });
                    }
                    record_rewrites.insert(pname, fmap);
                }
            }
        }

        // 2. Validate `tx` body (`PUI210`, `PUI211`, `PUI212`, `PUI213`, `PUI214`, `PUI601`, `PUI620`, `PUI802`)!
        let draft_name = tx.draft_param.ident_name().unwrap_or("d").to_owned();
        let slice_type = resolve_tx_slice_type(self.prog, self.layout, mod_id, &tx.draft_param)
            .or_else(|| self.layout.root_type.clone())
            .unwrap_or(ModelType::Number);

        self.validate_tx_body(mod_id, &draft_name, tx.fx_param.as_deref(), &tx.body);

        let fn_name = format!("__pui_tx_{}_{}", tid, sanitize_ident(&tx.local_name));
        let slice_ts = slice_type.ts_type_str(&self.layout.structs);

        // Register lenses if this transaction targets a nested struct slice on root `Model`
        if let Some(root_sid) = self.layout.root_struct
            && let ModelType::Struct(target_sid) = slice_type
            && target_sid != root_sid
        {
            let mut chains = Vec::new();
            find_struct_field_paths(
                &self.layout.structs,
                root_sid,
                target_sid,
                &mut Vec::new(),
                &mut chains,
            );
            for ch in chains {
                self.ensure_lens(LensKind::StructPath(ch), ModelType::Struct(target_sid));
            }
        }

        // 3. Split oversized transaction bodies at top-level statement boundaries (`C3`)!
        let mut shapes_emitted = BTreeSet::new();
        if tx.body.len() > TX_SPLIT_STMT_THRESHOLD {
            let chunks: Vec<&[UiStmt]> = tx.body.chunks(TX_SPLIT_STMT_THRESHOLD).collect();
            self.split_functions.push(SplitFunctionRecord {
                original_name: tx.local_name.clone(),
                part_count: chunks.len(),
                reason: format!(
                    "{} top-level statements split into {} linear functions to stay within C3 register/planner limits",
                    tx.body.len(),
                    chunks.len()
                ),
            });
            let mut part_names = Vec::new();
            for (c_idx, chunk) in chunks.iter().enumerate() {
                let p_fn = format!("{fn_name}__part{c_idx}");
                self.emit_tx_function_body(
                    tid,
                    mod_id,
                    tx.span,
                    &p_fn,
                    &draft_name,
                    &slice_type,
                    &slice_ts,
                    &flat_params,
                    &record_rewrites,
                    tx.fx_param.as_deref(),
                    chunk,
                    &mut shapes_emitted,
                );
                part_names.push(p_fn);
            }
            // Wrapper function threading `_d` linearly across parts!
            let reg_sig = format_tx_param_sig(&slice_ts, &flat_params);
            let call_args = format_tx_forward_args(&flat_params);
            self.tx_defs
                .push_str(&format!("function {fn_name}({reg_sig}): {slice_ts} {{\n"));
            for p_fn in &part_names {
                self.tx_defs
                    .push_str(&format!("  _d = {p_fn}({call_args});\n"));
            }
            self.tx_defs.push_str("  return _d;\n}\n");
            if slice_type.is_non_scalar_heap() {
                self.ownership_obligations
                    .push((fn_name.clone(), mod_id, tx.span, true));
            }
        } else {
            self.emit_tx_function_body(
                tid,
                mod_id,
                tx.span,
                &fn_name,
                &draft_name,
                &slice_type,
                &slice_ts,
                &flat_params,
                &record_rewrites,
                tx.fx_param.as_deref(),
                &tx.body,
                &mut shapes_emitted,
            );
        }

        let write_paths: Vec<String> = self.summaries.txs[tid]
            .all_writes()
            .iter()
            .map(ModelPath::display_name)
            .collect();

        self.tx_infos.push(CompiledTxInfo {
            tx_id: tx.tx_id,
            name: tx.local_name.clone(),
            fn_name,
            slice_type,
            flat_params,
            shapes_emitted: shapes_emitted.into_iter().collect(),
            write_paths,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_tx_function_body(
        &mut self,
        tid: usize,
        mod_id: ModuleId,
        tx_span: Span,
        fn_name: &str,
        draft_name: &str,
        slice_type: &ModelType,
        slice_ts: &str,
        flat_params: &[FlattenedQueueParam],
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        fx_param: Option<&str>,
        stmts: &[UiStmt],
        shapes_emitted: &mut BTreeSet<String>,
    ) {
        let reg_sig = format_tx_param_sig(slice_ts, flat_params);
        let mut body_out = String::new();
        // Spillover arguments beyond register parameter 7 (`1 + 7 = 8` C3 limit) are loaded from static queue slots!
        for (idx, fp) in flat_params.iter().enumerate().skip(7) {
            let slot_idx = idx - 7;
            if fp.is_string {
                body_out.push_str(&format!(
                    "  const {}: {} = __PUI_TX_OSTR[{slot_idx}];\n",
                    fp.param_name, fp.ts_type
                ));
            } else if fp.ts_type == "boolean" {
                body_out.push_str(&format!(
                    "  const {}: boolean = __PUI_TX_ONUM[{slot_idx}] !== 0;\n",
                    fp.param_name
                ));
            } else {
                body_out.push_str(&format!(
                    "  const {}: number = __PUI_TX_ONUM[{slot_idx}];\n",
                    fp.param_name
                ));
            }
        }

        let mut cursors: BTreeMap<String, CursorTarget> = BTreeMap::new();
        cursors.insert(draft_name.to_owned(), CursorTarget::Struct(Vec::new()));

        let mut saw_model_reuse = false;
        self.lower_tx_stmt_block(
            tid,
            mod_id,
            slice_type,
            record_rewrites,
            fx_param,
            &mut cursors,
            stmts,
            &mut body_out,
            2,
            &mut saw_model_reuse,
            shapes_emitted,
        );

        // Ensure Perceus sees at least one reuse site on `_d` so `PERCEUS_UNIQUE` is always granted
        // even for effect-only / workspace-buffer-only transactions!
        if !saw_model_reuse && matches!(slice_type, ModelType::Struct(_)) {
            shapes_emitted.insert("identity-spread".to_owned());
            body_out.push_str("  return { ..._d };\n");
        } else {
            body_out.push_str("  return _d;\n");
        }

        self.tx_defs.push_str(&format!(
            "function {fn_name}({reg_sig}): {slice_ts} {{\n{body_out}}}\n"
        ));

        if slice_type.is_non_scalar_heap() {
            self.ownership_obligations
                .push((fn_name.to_owned(), mod_id, tx_span, true));
        }
    }

    // ---- Validation (`PUI210`..`PUI214`, `PUI601`, `PUI620`, `PUI802`) ----

    fn validate_tx_body(
        &mut self,
        mod_id: ModuleId,
        draft_name: &str,
        fx_param: Option<&str>,
        stmts: &[UiStmt],
    ) {
        let mut draft_aliases: BTreeSet<String> = BTreeSet::from([draft_name.to_owned()]);
        self.validate_tx_stmts(mod_id, fx_param, &mut draft_aliases, stmts);
    }

    fn validate_tx_stmts(
        &mut self,
        mod_id: ModuleId,
        fx_param: Option<&str>,
        draft_aliases: &mut BTreeSet<String>,
        stmts: &[UiStmt],
    ) {
        for s in stmts {
            let expr_nodes = count_stmt_expr_nodes(s);
            if !matches!(s, UiStmt::Block(..)) && expr_nodes > MAX_UNSPLITTABLE_EXPR_NODES {
                let ui_sp = self.prog.span_of(mod_id, s.span());
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI802",
                    ui_sp,
                    format!(
                        "Single transaction statement contains {expr_nodes} expression nodes and cannot be split inside the 256-register window."
                    ),
                    "Break complex expressions into sequential statements so the compiler can split at statement boundaries.",
                ));
            }

            match s {
                UiStmt::Try { span, .. } => {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI210",
                        ui_sp,
                        "`try` / `catch` / `finally` is not allowed inside a transaction body because catch regions disable Perceus in-place reuse.",
                        "Keep transactions total and handle fallible I/O through a `request` port returning `Result<T, E>`.",
                    ));
                }
                UiStmt::Fn(f) => {
                    if f.is_async || f.is_generator {
                        let ui_sp = self.prog.span_of(mod_id, f.span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI211",
                            ui_sp,
                            "Nested `async` or generator functions are not allowed inside a transaction.",
                            "Keep transactions synchronous and emit port requests via `fx.request(...)`.",
                        ));
                    }
                    if stmts_mention_any(&f.body, draft_aliases) {
                        let ui_sp = self.prog.span_of(mod_id, f.span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI212",
                            ui_sp,
                            "A nested function inside a transaction cannot capture the `Draft` or a draft cursor.",
                            "Use top-level `tx(...)` composition or loops directly in the transaction body.",
                        ));
                    }
                }
                UiStmt::ForIn {
                    object, body, span, ..
                } => {
                    if expr_starts_at_draft(object, draft_aliases) {
                        let ui_sp = self.prog.span_of(mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI213",
                            ui_sp,
                            "`for...in` on a draft object destroys `PackedStruct` layout.",
                            "Iterate draft arrays with `for (const it of d.items)` or access named fields directly.",
                        ));
                    }
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, object);
                    self.validate_tx_stmts(
                        mod_id,
                        fx_param,
                        draft_aliases,
                        std::slice::from_ref(body),
                    );
                }
                UiStmt::Return(Some(ret_e), span) => {
                    if expr_starts_at_draft(ret_e, draft_aliases) {
                        let ui_sp = self.prog.span_of(mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI212",
                            ui_sp,
                            "Returning a `Draft` reference or draft cursor from a transaction lets the draft escape.",
                            "Use a bare early `return;` — transactions mutate their draft parameter in place.",
                        ));
                    }
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, ret_e);
                }
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let Some(init) = &d.init {
                            self.validate_tx_expr(mod_id, fx_param, draft_aliases, init);
                            if let UiBindingPattern::Ident(vname, _) = &d.pattern
                                && expr_starts_at_draft(init, draft_aliases)
                            {
                                draft_aliases.insert(vname.clone());
                            }
                        }
                    }
                }
                UiStmt::Block(b, _) => {
                    self.validate_tx_stmts(mod_id, fx_param, draft_aliases, b);
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, cond);
                    self.validate_tx_stmts(
                        mod_id,
                        fx_param,
                        draft_aliases,
                        std::slice::from_ref(then_branch),
                    );
                    if let Some(el) = else_branch {
                        self.validate_tx_stmts(
                            mod_id,
                            fx_param,
                            draft_aliases,
                            std::slice::from_ref(el),
                        );
                    }
                }
                UiStmt::Switch { disc, cases, .. } => {
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, disc);
                    for c in cases {
                        if let Some(t) = &c.test {
                            self.validate_tx_expr(mod_id, fx_param, draft_aliases, t);
                        }
                        self.validate_tx_stmts(mod_id, fx_param, draft_aliases, &c.stmts);
                    }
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
                                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
                                    }
                                }
                            }
                            UiForInit::Expr(e) => {
                                self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
                            }
                        }
                    }
                    if let Some(c) = cond {
                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, c);
                    }
                    if let Some(u) = update {
                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, u);
                    }
                    self.validate_tx_stmts(
                        mod_id,
                        fx_param,
                        draft_aliases,
                        std::slice::from_ref(body),
                    );
                }
                UiStmt::ForOf {
                    binding,
                    iterable,
                    body,
                    ..
                } => {
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, iterable);
                    let mut inner_aliases = draft_aliases.clone();
                    if expr_starts_at_draft(iterable, draft_aliases)
                        && let UiBindingPattern::Ident(bname, _) = binding
                    {
                        inner_aliases.insert(bname.clone());
                    }
                    self.validate_tx_stmts(
                        mod_id,
                        fx_param,
                        &mut inner_aliases,
                        std::slice::from_ref(body),
                    );
                }
                UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, cond);
                    self.validate_tx_stmts(
                        mod_id,
                        fx_param,
                        draft_aliases,
                        std::slice::from_ref(body),
                    );
                }
                UiStmt::Expr(e, _) | UiStmt::Throw(e, _) => {
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn validate_tx_expr(
        &mut self,
        mod_id: ModuleId,
        fx_param: Option<&str>,
        draft_aliases: &BTreeSet<String>,
        expr: &UiExpr,
    ) {
        match expr {
            UiExpr::Unary {
                op: UnaryOp::Await,
                span,
                ..
            } => {
                let ui_sp = self.prog.span_of(mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI211",
                    ui_sp,
                    "`await` is not allowed inside a transaction.",
                    "Use `fx.request(Port.op(...), (res) => nextTx(d, res))` for asynchronous operations.",
                ));
            }
            UiExpr::Unary {
                op: UnaryOp::Delete,
                expr: inner,
                span,
            } => {
                if expr_starts_at_draft(inner, draft_aliases) {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI213",
                        ui_sp,
                        "`delete` on a draft property destroys `PackedStruct` layout.",
                        "Type the field as `T | null` and assign `null`.",
                    ));
                }
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, inner);
            }
            UiExpr::Arrow {
                is_async,
                params,
                body,
                span,
                ..
            } => {
                if *is_async {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI211",
                        ui_sp,
                        "`async` closures are not allowed inside a transaction.",
                        "Use synchronous predicates or `fx.request(...)`.",
                    ));
                }
                let shadowed: BTreeSet<String> = params
                    .iter()
                    .filter_map(|p| p.ident_name().map(str::to_owned))
                    .collect();
                let active: BTreeSet<String> =
                    draft_aliases.difference(&shadowed).cloned().collect();
                let captures = match body {
                    UiArrowBody::Expr(e) => expr_mentions_any(e, &active),
                    UiArrowBody::Block(b) => stmts_mention_any(b, &active),
                };
                if captures {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI212",
                        ui_sp,
                        "A closure inside a transaction cannot capture `Draft` or a draft cursor.",
                        "Read needed scalar values into `const` variables before the arrow or use a `for` loop.",
                    ));
                }
            }
            UiExpr::FnExpr {
                is_async,
                is_generator,
                body,
                span,
                ..
            } => {
                if *is_async || *is_generator {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI211",
                        ui_sp,
                        "`async` and generator functions are not allowed inside a transaction.",
                        "Keep transaction code synchronous.",
                    ));
                }
                if stmts_mention_any(body, draft_aliases) {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI212",
                        ui_sp,
                        "Function expression captures `Draft`, causing the draft reference to escape.",
                        "Avoid closures inside transactions.",
                    ));
                }
            }
            UiExpr::New {
                callee, args, span, ..
            } => {
                if let UiExpr::Ident(cname, _) = callee.peel_parens()
                    && cname == "Date"
                {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI214",
                        ui_sp,
                        "`new Date()` reads the host clock directly inside a transaction, breaking replay determinism.",
                        "Pass `nowMs: number` from a timer subscription (`sub.every`) or request time via a port.",
                    ));
                }
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
                    }
                }
            }
            UiExpr::Call {
                callee, args, span, ..
            } => {
                // 1. `fx.send(...)`, `fx.request(...)`, `fx.run(...)`
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && fx_param == Some(obj_n.as_str())
                {
                    match prop.as_str() {
                        "run" => {
                            let ui_sp = self.prog.span_of(mod_id, *span);
                            let diag = if self.strict_mode {
                                UiDiagnostic::error(
                                    "PUI601",
                                    ui_sp,
                                    "`fx.run(...)` escape hatch cannot be recorded or replayed and is forbidden in strict mode.",
                                    "Declare a typed `port(...)` with `command` or `request` and use `fx.send(...)` / `fx.request(...)`.",
                                )
                            } else {
                                UiDiagnostic::warning(
                                    "PUI601",
                                    ui_sp,
                                    "`fx.run(...)` cannot be replayed deterministically.",
                                    "Prefer a typed `port(...)` with `fx.send(...)` or `fx.request(...)`.",
                                )
                            };
                            self.prog.diagnostics.push(diag);
                            return;
                        }
                        "send" | "request" => {
                            if let Some(UiCallArg::Expr(cmd_expr)) = args.first() {
                                self.check_port_capability_in_cmd(mod_id, cmd_expr);
                                // Validate command arguments inside `Port.op(arg0, arg1)` without flagging `Port.op` as a direct effect!
                                if let UiExpr::Call { args: cmd_args, .. } = cmd_expr.peel_parens()
                                {
                                    for ca in cmd_args {
                                        {
                                            let (UiCallArg::Expr(ce) | UiCallArg::Spread(ce, _)) =
                                                ca;
                                            self.validate_tx_expr(
                                                mod_id,
                                                fx_param,
                                                draft_aliases,
                                                ce,
                                            );
                                        }
                                    }
                                }
                            }
                            return;
                        }
                        _ => {}
                    }
                }

                // 2. Direct effect check (`PUI214`): `Date.now()`, `Math.random()`, `ui.*`, `fetch`, or `Port.op(...)` called directly NOT inside `fx.send`/`fx.request`!
                if let Some(reason) = is_impure_global_call(self.prog, mod_id, callee) {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI214",
                        ui_sp,
                        format!("Direct effect inside transaction body ({reason}) breaks replay determinism (I4/I9)."),
                        "Emit commands through `fx.send(Port.op(...))` or receive timestamps/randomness via subscription arguments.",
                    ));
                    return;
                }

                // 3. Methods on a draft path (`PUI213` vs allowed linear array operations!)
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && expr_starts_at_draft(object, draft_aliases)
                {
                    if matches!(
                        prop.as_str(),
                        "map"
                            | "filter"
                            | "forEach"
                            | "sort"
                            | "slice"
                            | "concat"
                            | "flat"
                            | "flatMap"
                            | "fill"
                            | "copyWithin"
                    ) {
                        let ui_sp = self.prog.span_of(mod_id, *span);
                        let hint = match prop.as_str() {
                            "sort" => {
                                "Use `arr.sortBy((it) => it.key)` instead of native `arr.sort(...)`."
                            }
                            "filter" => {
                                "Use `arr.removeWhere((it) => !keep(it))` to mutate in place."
                            }
                            "forEach" | "map" => {
                                "Use `for (const it of arr) { ... }` instead of closure-taking array methods."
                            }
                            _ => {
                                "Use Perceus-UI's linear `Draft<T[]>` operations (`push`, `pop`, `insert`, `removeAt`, `removeWhere`, `sortBy`, `swap`, `move`, `clear`, `truncate`)."
                            }
                        };
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI213",
                            ui_sp,
                            format!(
                                "Native array method `draft.{prop}(...)` breaks `PackedStruct` layout or unique tree ownership."
                            ),
                            hint,
                        ));
                        return;
                    }

                    // Inline arrow predicates on `removeWhere` and `sortBy` are expanded without closures;
                    // still check that they don't do effects (`PUI214`) or native methods!
                    if matches!(prop.as_str(), "removeWhere" | "sortBy") {
                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, object);
                        if let Some(UiCallArg::Expr(pred)) = args.first()
                            && let UiExpr::Arrow { body, .. } = pred.peel_parens()
                        {
                            let empty = BTreeSet::new();
                            match body {
                                UiArrowBody::Expr(be) => {
                                    self.validate_tx_expr(mod_id, fx_param, &empty, be);
                                }
                                UiArrowBody::Block(bs) => {
                                    let mut emp = BTreeSet::new();
                                    self.validate_tx_stmts(mod_id, fx_param, &mut emp, bs);
                                }
                            }
                        }
                        return;
                    }
                }

                // 4. `JSON.stringify(d)` / `Object.keys(d)` inside `tx` -> also report `PUI213` if on draft!
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && ((obj_n == "JSON" && prop == "stringify")
                        || (obj_n == "Object"
                            && matches!(
                                prop.as_str(),
                                "keys" | "values" | "entries" | "freeze" | "assign"
                            )))
                    && args.first().is_some_and(|a| match a {
                        UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => {
                            expr_starts_at_draft(e, draft_aliases)
                        }
                    })
                {
                    let ui_sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI213",
                        ui_sp,
                        format!("`{obj_n}.{prop}` cannot be applied to a `Draft` inside a transaction."),
                        "Use `encode(d.slice)` for serialization or access declared `interface` fields directly.",
                    ));
                    return;
                }

                // 5. Passing raw `Draft` object (not a scalar field) to an unknown external function -> `PUI212`!
                let is_allowed_draft_callee = matches!(
                    self.prog.resolve_member_symbol(mod_id, callee),
                    Some(
                        ResolvedSymbol::Tx(_)
                            | ResolvedSymbol::Helper(_)
                            | ResolvedSymbol::Intrinsic(
                                IntrinsicKind::Encode
                                    | IntrinsicKind::Clone
                                    | IntrinsicKind::NextRandom
                                    | IntrinsicKind::Count
                                    | IntrinsicKind::Sum
                                    | IntrinsicKind::Min
                                    | IntrinsicKind::Max,
                            ),
                    )
                );
                if !is_allowed_draft_callee
                    && !(matches!(callee.peel_parens(), UiExpr::Member { object, .. } if expr_starts_at_draft(object, draft_aliases)))
                {
                    for a in args {
                        if let UiCallArg::Expr(ae) | UiCallArg::Spread(ae, _) = a
                            && let UiExpr::Ident(aname, asp) = ae.peel_parens()
                            && draft_aliases.contains(aname)
                        {
                            let ui_sp = self.prog.span_of(mod_id, *asp);
                            self.prog.diagnostics.push(UiDiagnostic::error(
                                "PUI212",
                                ui_sp,
                                format!("Passing draft `{aname}` to an external non-borrowing function lets the draft reference escape."),
                                "Pass only scalar/string fields or call a pure helper / sub-transaction.",
                            ));
                        }
                    }
                }

                self.validate_tx_expr(mod_id, fx_param, draft_aliases, callee);
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
                    }
                }
            }
            UiExpr::Paren(e, _)
            | UiExpr::NonNull(e, _)
            | UiExpr::TypeAs { expr: e, .. }
            | UiExpr::Unary { expr: e, .. }
            | UiExpr::Update { expr: e, .. }
            | UiExpr::Member { object: e, .. } => {
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
            }
            UiExpr::Index { object, index, .. } => {
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, object);
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, index);
            }
            UiExpr::Binary { left, right, .. }
            | UiExpr::Assign {
                target: left,
                value: right,
                ..
            } => {
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, left);
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, right);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, cond);
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, then_expr);
                self.validate_tx_expr(mod_id, fx_param, draft_aliases, else_expr);
            }
            UiExpr::Array(elems, _) => {
                for el in elems {
                    if let UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) = el {
                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
                    }
                }
            }
            UiExpr::Object(props, _) => {
                for p in props {
                    if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } =
                        p
                    {
                        self.validate_tx_expr(mod_id, fx_param, draft_aliases, value);
                    }
                }
            }
            UiExpr::Template { parts, .. } => {
                for (e, _) in parts {
                    self.validate_tx_expr(mod_id, fx_param, draft_aliases, e);
                }
            }
            _ => {}
        }
    }

    fn check_port_capability_in_cmd(&mut self, mod_id: ModuleId, cmd_expr: &UiExpr) {
        if let UiExpr::Call { callee, span, .. } = cmd_expr.peel_parens()
            && let UiExpr::Member { object, .. } = callee.peel_parens()
            && let Some(ResolvedSymbol::Port(pid)) = self.prog.resolve_member_symbol(mod_id, object)
        {
            let cap = self.prog.ports[pid].capability.clone();
            if let Some(allowed) = self.allowed_capabilities
                && !allowed.contains(&cap)
            {
                let ui_sp = self.prog.span_of(mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI620",
                    ui_sp,
                    format!(
                        "Port capability `\"{cap}\"` is not declared in the application's allowed capabilities."
                    ),
                    format!(
                        "Add `\"{cap}\"` to `engine.capabilities.requires` in the application manifest."
                    ),
                ));
            }
        }
    }

    // ---- Perceus-Qualified Statement & Draft-Mutation Lowering ----

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn lower_tx_stmt_block(
        &mut self,
        tid: usize,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        fx_param: Option<&str>,
        cursors: &mut BTreeMap<String, CursorTarget>,
        stmts: &[UiStmt],
        out: &mut String,
        indent: usize,
        saw_model_reuse: &mut bool,
        shapes_emitted: &mut BTreeSet<String>,
    ) {
        let pad = " ".repeat(indent);
        let mut pending_struct_writes: Vec<(Vec<String>, String)> = Vec::new();

        let flush_pending = |this: &mut Self,
                             pending: &mut Vec<(Vec<String>, String)>,
                             out: &mut String,
                             saw: &mut bool,
                             shapes: &mut BTreeSet<String>| {
            if pending.is_empty() {
                return;
            }
            let mut writes = std::mem::take(pending);
            for (ch, rhs_ts) in &mut writes {
                if rhs_ts.contains("_d") {
                    let uid = this.fresh_uid();
                    let tmp = format!("__pw_{uid}");
                    out.push_str(&format!("{pad}const {tmp} = __pui_id({rhs_ts});\n"));
                    *rhs_ts = tmp;
                } else if rhs_ts.contains('{') || rhs_ts.contains('[') {
                    let uid = this.fresh_uid();
                    let tmp = format!("__pw_{uid}");
                    let annot = this
                        .layout
                        .resolve_field_chain(slice_type, ch)
                        .map(|mty| format!(": {}", mty.ts_type_str(&this.layout.structs)))
                        .unwrap_or_default();
                    out.push_str(&format!("{pad}const {tmp}{annot} = {rhs_ts};\n"));
                    *rhs_ts = tmp;
                }
            }
            let dirty_paths: Vec<ModelPath> = writes
                .iter()
                .map(|(ch, _)| ModelPath::Field(ch.clone()))
                .collect();
            this.emit_root_write_dirty(tid, &dirty_paths, out, indent);
            let spread_rhs = this.build_merged_spread_expr("_d", slice_type, &writes, shapes);
            out.push_str(&format!("{pad}_d = {spread_rhs};\n"));
            *saw = true;
        };

        for stmt in stmts {
            // If `stmt` is `UiStmt::Expr` containing `nextRandom(...)`, flush pending writes, hoist `nextRandom(...)`
            // via spread-friendly `SetPackedSlot`, and then lower the rewritten expression!
            if let UiStmt::Expr(expr, _) = stmt
                && self.expr_contains_next_random(mod_id, expr)
            {
                flush_pending(
                    self,
                    &mut pending_struct_writes,
                    out,
                    saw_model_reuse,
                    shapes_emitted,
                );
                let rewritten = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    expr,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                if let Some((field_chain, rhs_ts)) = self.try_extract_struct_field_write(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    &rewritten,
                ) {
                    pending_struct_writes.push((field_chain, rhs_ts));
                } else {
                    self.lower_tx_expr_stmt(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        fx_param,
                        cursors,
                        &rewritten,
                        out,
                        indent,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                }
                continue;
            }

            // Try recognizing a simple mergeable struct field write `d.a = v` or `d.a.b += v`!
            if let UiStmt::Expr(expr, _) = stmt
                && let Some((field_chain, rhs_ts)) = self.try_extract_struct_field_write(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    expr,
                )
            {
                // Notice: if `rhs_ts` reads `_d`, evaluate it against current `_d`; if a prior
                // pending write already wrote an overlapping path, flush before pushing!
                let overlaps = pending_struct_writes.iter().any(|(prev_p, _)| {
                    prev_p == &field_chain || rhs_ts.contains(&format!("_d.{}", prev_p.join(".")))
                });
                if overlaps {
                    flush_pending(
                        self,
                        &mut pending_struct_writes,
                        out,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                }
                pending_struct_writes.push((field_chain, rhs_ts));
                continue;
            }

            // Any other statement flushes pending merged struct field writes first
            flush_pending(
                self,
                &mut pending_struct_writes,
                out,
                saw_model_reuse,
                shapes_emitted,
            );

            match stmt {
                UiStmt::Empty(_) => {}
                UiStmt::Block(inner, _) => {
                    let mut child_cursors = cursors.clone();
                    self.lower_tx_stmt_block(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        fx_param,
                        &mut child_cursors,
                        inner,
                        out,
                        indent,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                }
                UiStmt::Return(_, _) => {
                    out.push_str(&format!("{pad}return _d;\n"));
                }
                UiStmt::Var { kind, decls, .. } => {
                    let kw = if *kind == VarDeclKind::Const {
                        "const"
                    } else {
                        "let"
                    };
                    for d in decls {
                        let Some(vname) = (match &d.pattern {
                            UiBindingPattern::Ident(n, _) => Some(n.clone()),
                            _ => None,
                        }) else {
                            continue;
                        };
                        let Some(init) = &d.init else {
                            out.push_str(&format!("{pad}{kw} {vname};\n"));
                            continue;
                        };

                        // Check if this is a draft cursor `const it = d.items[i];` or `const sub = d.clock;`!
                        if let Some(ct) = self.try_resolve_cursor_init(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            init,
                            out,
                            indent,
                        ) {
                            // Only treat as compile-time cursor if target is a non-scalar struct/array!
                            let target_mty = match &ct {
                                CursorTarget::Struct(ch) => {
                                    self.layout.resolve_field_chain(slice_type, ch)
                                }
                                CursorTarget::ArrayElem { arr_chain, .. } => {
                                    match self.layout.resolve_field_chain(slice_type, arr_chain) {
                                        Some(ModelType::Array(e)) => Some(*e),
                                        _ => None,
                                    }
                                }
                            };
                            if target_mty.is_some_and(|t| t.is_non_scalar_heap()) {
                                cursors.insert(vname, ct);
                                continue;
                            }
                        }

                        // Check if `const x = d.items.removeAt(i)` / `pop()` / `shift()` (ownership move!)
                        if let Some(moved_ts) = self.try_lower_moving_array_call(
                            tid,
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            init,
                            out,
                            indent,
                            saw_model_reuse,
                            shapes_emitted,
                        ) {
                            out.push_str(&format!("{pad}{kw} {vname} = {moved_ts};\n"));
                            continue;
                        }

                        let exp_mty = d.ty.as_ref().and_then(|ut| match ut {
                            crate::engine::compiler::ui::ast::UiType::Ref { name, .. } => self
                                .layout
                                .structs
                                .iter()
                                .find(|s| s.original_name == *name)
                                .map(|s| ModelType::Struct(s.id)),
                            _ => None,
                        });
                        let init_rewritten = if self.expr_contains_next_random(mod_id, init) {
                            Some(self.hoist_next_random_in_expr(
                                tid,
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                init,
                                out,
                                indent,
                                saw_model_reuse,
                                shapes_emitted,
                            ))
                        } else {
                            None
                        };
                        let rhs = self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            init_rewritten.as_ref().unwrap_or(init),
                            exp_mty.as_ref(),
                        );
                        out.push_str(&format!("{pad}{kw} {vname} = {rhs};\n"));
                    }
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    span: if_span,
                } => {
                    let cond_ts = if let UiExpr::Call { callee, args, .. } = cond.peel_parens()
                        && let Some(ResolvedSymbol::Helper(hid)) =
                            self.prog.resolve_member_symbol(mod_id, callee)
                        && self.prog.modules[self.prog.helpers[hid].module_id]
                            .logical_path
                            .ends_with("perceus-ui/nav.tsx")
                        && self.prog.helpers[hid].local_name == "pop"
                        && let Some(UiCallArg::Expr(nav_arg)) = args.first()
                        && let Some(DraftLValue::StructField(nav_chain)) = self
                            .resolve_draft_lvalue(
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                nav_arg,
                            )
                    {
                        let mut stack_chain = nav_chain.clone();
                        stack_chain.push("stack".to_owned());
                        let mut index_chain = nav_chain.clone();
                        index_chain.push("index".to_owned());
                        let nav_ts = if nav_chain.is_empty() {
                            "_d".to_owned()
                        } else {
                            format!("_d.{}", nav_chain.join("."))
                        };
                        let uid = self.fresh_uid();
                        let pop_flag = format!("__pop_ok_{uid}");
                        let idx_tmp = format!("__nav_idx_{uid}");
                        out.push_str(&format!(
                            "{pad}let {pop_flag} = false;\n{pad}if ({nav_ts}.stack.length > 1) {{\n"
                        ));
                        let _ = self.emit_linear_array_op_stmt(
                            tid,
                            mod_id,
                            *if_span,
                            slice_type,
                            record_rewrites,
                            cursors,
                            &stack_chain,
                            "pop",
                            &[],
                            None,
                            out,
                            indent + 2,
                            saw_model_reuse,
                            shapes_emitted,
                        );
                        out.push_str(&format!(
                            "{pad}  const {idx_tmp} = ({nav_ts}.stack.length - 1);\n"
                        ));
                        self.emit_root_write_dirty(
                            tid,
                            &[ModelPath::Field(index_chain.clone())],
                            out,
                            indent + 2,
                        );
                        let sp_rhs = self.build_merged_spread_expr(
                            "_d",
                            slice_type,
                            &[(index_chain, idx_tmp)],
                            shapes_emitted,
                        );
                        out.push_str(&format!(
                            "{pad}  _d = {sp_rhs};\n{pad}  {pop_flag} = true;\n{pad}}}\n"
                        ));
                        *saw_model_reuse = true;
                        pop_flag
                    } else {
                        self.emit_tx_cond_expr(mod_id, slice_type, record_rewrites, cursors, cond)
                    };
                    out.push_str(&format!("{pad}if ({cond_ts}) {{\n"));
                    // Set conditional dirty bits on branch entry
                    let dom_id = self.summaries.txs[tid].domain_id;
                    let cond_w = &self.summaries.txs[tid].conditional_writes;
                    if !cond_w.is_empty() {
                        let cmask = self.dirty.domains[dom_id].write_mask_for(cond_w);
                        emit_set_dirty_words(out, dom_id, &cmask, indent + 2);
                    }
                    let mut then_c = cursors.clone();
                    self.lower_tx_stmt_block(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        fx_param,
                        &mut then_c,
                        stmt_as_slice(then_branch),
                        out,
                        indent + 2,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                    if let Some(el) = else_branch {
                        out.push_str(&format!("{pad}}} else {{\n"));
                        let mut else_c = cursors.clone();
                        self.lower_tx_stmt_block(
                            tid,
                            mod_id,
                            slice_type,
                            record_rewrites,
                            fx_param,
                            &mut else_c,
                            stmt_as_slice(el),
                            out,
                            indent + 2,
                            saw_model_reuse,
                            shapes_emitted,
                        );
                    }
                    out.push_str(&format!("{pad}}}\n"));
                }
                UiStmt::Switch { disc, cases, .. } => {
                    let disc_ts =
                        self.emit_tx_cond_expr(mod_id, slice_type, record_rewrites, cursors, disc);
                    out.push_str(&format!("{pad}switch ({disc_ts}) {{\n"));
                    let dom_id = self.summaries.txs[tid].domain_id;
                    let cond_w = &self.summaries.txs[tid].conditional_writes;
                    let cmask = self.dirty.domains[dom_id].write_mask_for(cond_w);
                    for c in cases {
                        match &c.test {
                            Some(t) => {
                                let t_ts = self.emit_tx_value_expr(
                                    mod_id,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    t,
                                    None,
                                );
                                out.push_str(&format!("{pad}  case {t_ts}: {{\n"));
                            }
                            None => out.push_str(&format!("{pad}  default: {{\n")),
                        }
                        emit_set_dirty_words(out, dom_id, &cmask, indent + 4);
                        let mut case_c = cursors.clone();
                        self.lower_tx_stmt_block(
                            tid,
                            mod_id,
                            slice_type,
                            record_rewrites,
                            fx_param,
                            &mut case_c,
                            &c.stmts,
                            out,
                            indent + 4,
                            saw_model_reuse,
                            shapes_emitted,
                        );
                        out.push_str(&format!("{pad}  }}\n"));
                    }
                    out.push_str(&format!("{pad}}}\n"));
                }
                UiStmt::For {
                    init,
                    cond,
                    update,
                    body,
                    ..
                } => {
                    let init_ts = match init.as_deref() {
                        None => String::new(),
                        Some(UiForInit::Expr(e)) => self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            e,
                            None,
                        ),
                        Some(UiForInit::Var { decls, .. }) => {
                            let mut parts = Vec::new();
                            for d in decls {
                                if let UiBindingPattern::Ident(n, _) = &d.pattern {
                                    let r = d.init.as_ref().map_or_else(
                                        || "0".to_owned(),
                                        |ie| {
                                            self.emit_tx_value_expr(
                                                mod_id,
                                                slice_type,
                                                record_rewrites,
                                                cursors,
                                                ie,
                                                None,
                                            )
                                        },
                                    );
                                    parts.push(format!("{n} = {r}"));
                                }
                            }
                            format!("let {}", parts.join(", "))
                        }
                    };
                    let cond_ts = cond.as_ref().map_or_else(String::new, |ce| {
                        self.emit_tx_cond_expr(mod_id, slice_type, record_rewrites, cursors, ce)
                    });
                    let upd_ts = update.as_ref().map_or_else(String::new, |ue| {
                        self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            ue,
                            None,
                        )
                    });
                    out.push_str(&format!("{pad}for ({init_ts}; {cond_ts}; {upd_ts}) {{\n"));
                    let dom_id = self.summaries.txs[tid].domain_id;
                    let cmask = self.dirty.domains[dom_id]
                        .write_mask_for(&self.summaries.txs[tid].conditional_writes);
                    emit_set_dirty_words(out, dom_id, &cmask, indent + 2);
                    let mut loop_c = cursors.clone();
                    self.lower_tx_stmt_block(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        fx_param,
                        &mut loop_c,
                        stmt_as_slice(body),
                        out,
                        indent + 2,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                    out.push_str(&format!("{pad}}}\n"));
                }
                UiStmt::ForOf {
                    binding,
                    iterable,
                    body,
                    ..
                } => {
                    // Rewrite `for (const it of d.items) { ... }` to an index loop with zero iterator allocation!
                    let uid = self.fresh_uid();
                    let idx_var = format!("__fi_{uid}");
                    if let Some(CursorTarget::Struct(arr_chain)) = self.try_resolve_cursor_init(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        iterable,
                        out,
                        indent,
                    ) {
                        let arr_access = format_chain_access("_d", &arr_chain);
                        out.push_str(&format!(
                            "{pad}for (let {idx_var} = 0; {idx_var} < {arr_access}.length; {idx_var}++) {{\n"
                        ));
                        let dom_id = self.summaries.txs[tid].domain_id;
                        let cmask = self.dirty.domains[dom_id]
                            .write_mask_for(&self.summaries.txs[tid].conditional_writes);
                        emit_set_dirty_words(out, dom_id, &cmask, indent + 2);
                        let mut loop_c = cursors.clone();
                        if let UiBindingPattern::Ident(bname, _) = binding {
                            loop_c.insert(
                                bname.clone(),
                                CursorTarget::ArrayElem {
                                    arr_chain,
                                    idx_var: idx_var.clone(),
                                },
                            );
                        }
                        self.lower_tx_stmt_block(
                            tid,
                            mod_id,
                            slice_type,
                            record_rewrites,
                            fx_param,
                            &mut loop_c,
                            stmt_as_slice(body),
                            out,
                            indent + 2,
                            saw_model_reuse,
                            shapes_emitted,
                        );
                        out.push_str(&format!("{pad}}}\n"));
                    } else {
                        let iter_ts = self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            iterable,
                            None,
                        );
                        let bname = match binding {
                            UiBindingPattern::Ident(n, _) => n.as_str(),
                            _ => "__it",
                        };
                        out.push_str(&format!(
                            "{pad}for (let {idx_var} = 0; {idx_var} < {iter_ts}.length; {idx_var}++) {{\n{pad}  const {bname} = {iter_ts}[{idx_var}];\n"
                        ));
                        let mut loop_c = cursors.clone();
                        self.lower_tx_stmt_block(
                            tid,
                            mod_id,
                            slice_type,
                            record_rewrites,
                            fx_param,
                            &mut loop_c,
                            stmt_as_slice(body),
                            out,
                            indent + 2,
                            saw_model_reuse,
                            shapes_emitted,
                        );
                        out.push_str(&format!("{pad}}}\n"));
                    }
                }
                UiStmt::While { cond, body, .. } => {
                    let cond_ts =
                        self.emit_tx_cond_expr(mod_id, slice_type, record_rewrites, cursors, cond);
                    out.push_str(&format!("{pad}while ({cond_ts}) {{\n"));
                    let dom_id = self.summaries.txs[tid].domain_id;
                    let cmask = self.dirty.domains[dom_id]
                        .write_mask_for(&self.summaries.txs[tid].conditional_writes);
                    emit_set_dirty_words(out, dom_id, &cmask, indent + 2);
                    let mut loop_c = cursors.clone();
                    self.lower_tx_stmt_block(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        fx_param,
                        &mut loop_c,
                        stmt_as_slice(body),
                        out,
                        indent + 2,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                    out.push_str(&format!("{pad}}}\n"));
                }
                UiStmt::DoWhile { body, cond, .. } => {
                    out.push_str(&format!("{pad}do {{\n"));
                    let mut loop_c = cursors.clone();
                    self.lower_tx_stmt_block(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        fx_param,
                        &mut loop_c,
                        stmt_as_slice(body),
                        out,
                        indent + 2,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                    let cond_ts =
                        self.emit_tx_cond_expr(mod_id, slice_type, record_rewrites, cursors, cond);
                    out.push_str(&format!("{pad}}} while ({cond_ts});\n"));
                }
                UiStmt::Break(lbl, _) => match lbl {
                    Some(l) => out.push_str(&format!("{pad}break {l};\n")),
                    None => out.push_str(&format!("{pad}break;\n")),
                },
                UiStmt::Continue(lbl, _) => match lbl {
                    Some(l) => out.push_str(&format!("{pad}continue {l};\n")),
                    None => out.push_str(&format!("{pad}continue;\n")),
                },
                UiStmt::Throw(e, _) => {
                    let ets = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        e,
                        None,
                    );
                    out.push_str(&format!("{pad}throw {ets};\n"));
                }
                UiStmt::Expr(expr, _) => {
                    self.lower_tx_expr_stmt(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        fx_param,
                        cursors,
                        expr,
                        out,
                        indent,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                }
                _ => {}
            }
        }

        flush_pending(
            self,
            &mut pending_struct_writes,
            out,
            saw_model_reuse,
            shapes_emitted,
        );
    }

    /// Recognizes `d.a = v`, `d.a.b += v`, `d.n++` (non-indexed struct field updates).
    fn try_extract_struct_field_write(
        &mut self,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
    ) -> Option<(Vec<String>, String)> {
        match expr.peel_parens() {
            UiExpr::Assign {
                op, target, value, ..
            } => {
                let DraftLValue::StructField(chain) = self.resolve_draft_lvalue(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    target,
                )?
                else {
                    return None;
                };
                if chain.is_empty() {
                    return None;
                }
                let field_mty = self.layout.resolve_field_chain(slice_type, &chain);
                let val_ts = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    value,
                    field_mty.as_ref(),
                );
                let lhs_read = format_chain_access("_d", &chain);
                let combined = match op.to_binary() {
                    None => val_ts,
                    Some(bop) => format!("({lhs_read} {} ({val_ts}))", bop.as_str()),
                };
                Some((chain, combined))
            }
            UiExpr::Update {
                op, expr: inner, ..
            } => {
                let DraftLValue::StructField(chain) =
                    self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, inner)?
                else {
                    return None;
                };
                if chain.is_empty() {
                    return None;
                }
                let lhs_read = format_chain_access("_d", &chain);
                let delta = if *op == UpdateOp::Inc { "+" } else { "-" };
                Some((chain, format!("({lhs_read} {delta} 1)")))
            }
            _ => None,
        }
    }

    fn build_merged_spread_expr(
        &mut self,
        base_expr: &str,
        base_type: &ModelType,
        writes: &[(Vec<String>, String)],
        shapes: &mut BTreeSet<String>,
    ) -> String {
        // Group writes by first path segment `head`
        type NestedWriteGroup = (String, Vec<(Vec<String>, String)>);
        let mut direct: Vec<(String, String)> = Vec::new();
        let mut nested_groups: Vec<NestedWriteGroup> = Vec::new();

        for (chain, val) in writes {
            if chain.len() == 1 {
                if let Some(ex) = direct.iter_mut().find(|(k, _)| k == &chain[0]) {
                    ex.1 = val.clone();
                } else {
                    direct.push((chain[0].clone(), val.clone()));
                }
            } else if chain.len() > 1 {
                let head = chain[0].clone();
                let rest = chain[1..].to_vec();
                if let Some((_, grp)) = nested_groups.iter_mut().find(|(k, _)| *k == head) {
                    grp.push((rest, val.clone()));
                } else {
                    nested_groups.push((head, vec![(rest, val.clone())]));
                }
            }
        }

        // Order override keys in exact `interface` declaration order!
        let mut ordered_overrides: Vec<(String, String)> = Vec::new();
        let field_order: Vec<String> = match base_type {
            ModelType::Struct(sid) => self.layout.structs[*sid]
                .fields
                .iter()
                .map(|f| f.name.clone())
                .collect(),
            _ => Vec::new(),
        };

        let mut push_key = |this: &mut Self, key: &str, shapes: &mut BTreeSet<String>| {
            if let Some((_, val)) = direct.iter().find(|(k, _)| k == key) {
                shapes.insert("spread-update".to_owned());
                ordered_overrides.push((key.to_owned(), val.clone()));
            } else if let Some((_, grp)) = nested_groups.iter().find(|(k, _)| k == key) {
                let child_ty = this
                    .layout
                    .resolve_single_field(base_type, key)
                    .unwrap_or(ModelType::Number);
                let child_access = format!("{base_expr}.{key}");
                // Depth 2 (`d.a.b = v`): inline nested spread `{ ..._d, a: { ..._d.a, b: v } }`!
                // Depth >= 3 (`d.a.b.c = v`): helper call `{ ..._d, a: __pui_deep_K(_d.a) }` so Perceus `LinearCall` qualifies to any depth!
                let all_depth1 = grp.iter().all(|(r, _)| r.len() == 1);
                if all_depth1 {
                    shapes.insert("nested-spread".to_owned());
                    let inner =
                        this.build_merged_spread_expr(&child_access, &child_ty, grp, shapes);
                    ordered_overrides.push((key.to_owned(), inner));
                } else {
                    shapes.insert("nested-helper-spread".to_owned());
                    let uid = this.fresh_uid();
                    let hname = format!("__pui_deep_{uid}");
                    let child_ts = child_ty.ts_type_str(&this.layout.structs);
                    // Note: inner `grp` expressions are evaluated before calling helper if they depend on locals!
                    let mut val_params = Vec::new();
                    let mut call_args = vec![child_access];
                    let mut helper_writes = Vec::new();
                    for (vi, (rpath, rval)) in grp.iter().enumerate() {
                        let vp = format!("__v{vi}");
                        val_params.push(format!("{vp}: any"));
                        call_args.push(rval.clone());
                        helper_writes.push((rpath.clone(), vp));
                    }
                    let h_body =
                        this.build_merged_spread_expr("_s", &child_ty, &helper_writes, shapes);
                    let sig = std::iter::once(format!("_s: {child_ts}"))
                        .chain(val_params)
                        .collect::<Vec<_>>()
                        .join(", ");
                    this.helper_defs.push_str(&format!(
                        "function {hname}({sig}): {child_ts} {{\n  return {h_body};\n}}\n"
                    ));
                    ordered_overrides
                        .push((key.to_owned(), format!("{hname}({})", call_args.join(", "))));
                }
            }
        };

        for fname in &field_order {
            push_key(self, fname, shapes);
        }
        // Any field not in `field_order` (e.g. untyped fallback)
        let remaining_keys: Vec<String> = direct
            .iter()
            .map(|(k, _)| k.clone())
            .chain(nested_groups.iter().map(|(k, _)| k.clone()))
            .filter(|k| !field_order.contains(k))
            .collect();
        for rk in remaining_keys {
            push_key(self, &rk, shapes);
        }

        if ordered_overrides.is_empty() {
            format!("{{ ...{base_expr} }}")
        } else {
            let fields_str = ordered_overrides
                .into_iter()
                .map(|(k, v)| format!("{k}: {v}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{ ...{base_expr}, {fields_str} }}")
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn lower_tx_expr_stmt(
        &mut self,
        tid: usize,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        fx_param: Option<&str>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
        out: &mut String,
        indent: usize,
        saw_model_reuse: &mut bool,
        shapes_emitted: &mut BTreeSet<String>,
    ) {
        let pad = " ".repeat(indent);
        match expr.peel_parens() {
            // 1. Array element / array element field assignment: `d.items[i] = v` or `d.items[i].done = !d.items[i].done`
            //    or numeric workspace buffer assignment `spectrum[i] = val`!
            UiExpr::Assign {
                op, target, value, ..
            } => {
                if let Some(DraftLValue::ArrayElem {
                    arr_chain,
                    idx_ts,
                    elem_sub,
                }) =
                    self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, target)
                {
                    let arr_ty = self.layout.resolve_field_chain(slice_type, &arr_chain);
                    let elem_ty = match arr_ty {
                        Some(ModelType::Array(e)) => *e,
                        _ => ModelType::Number,
                    };
                    let val_mty = self.layout.resolve_field_chain(&elem_ty, &elem_sub);
                    let val_ts = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        value,
                        val_mty.as_ref(),
                    );
                    self.emit_array_elem_update(
                        tid,
                        slice_type,
                        &arr_chain,
                        &elem_ty,
                        &idx_ts,
                        &elem_sub,
                        *op,
                        &val_ts,
                        out,
                        indent,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                    return;
                }

                // Numeric workspace buffer write `spectrum[i] = ...`
                if let UiExpr::Index { object, index, .. } = target.peel_parens()
                    && let Some(ResolvedSymbol::Buffer(bid)) =
                        self.prog.resolve_member_symbol(mod_id, object)
                {
                    let buf_mangled = self.prog.buffers[bid].mangled_name.clone();
                    let buf_id = self.prog.buffers[bid].buffer_id;
                    let idx_ts = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        index,
                        None,
                    );
                    let val_ts = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        value,
                        None,
                    );
                    out.push_str(&format!(
                        "{pad}{buf_mangled}[{idx_ts}] {} {val_ts};\n",
                        op.as_str()
                    ));
                    let bmask = self.dirty.domains[0]
                        .write_mask_for(std::iter::once(&ModelPath::Buffer(buf_id)));
                    emit_set_dirty_words(out, 0, &bmask, indent);
                    shapes_emitted.insert("workspace-buffer-write".to_owned());
                    return;
                }

                // Local variable assignment `count += 1`
                let lhs = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    target,
                    None,
                );
                let rhs = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    value,
                    None,
                );
                out.push_str(&format!("{pad}{lhs} {} {rhs};\n", op.as_str()));
            }

            UiExpr::Update {
                op, expr: inner, ..
            } => {
                if let Some(DraftLValue::ArrayElem {
                    arr_chain,
                    idx_ts,
                    elem_sub,
                }) =
                    self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, inner)
                {
                    let elem_ty = match self.layout.resolve_field_chain(slice_type, &arr_chain) {
                        Some(ModelType::Array(e)) => *e,
                        _ => ModelType::Number,
                    };
                    let assign_op = if *op == UpdateOp::Inc {
                        AssignOp::Add
                    } else {
                        AssignOp::Sub
                    };
                    self.emit_array_elem_update(
                        tid,
                        slice_type,
                        &arr_chain,
                        &elem_ty,
                        &idx_ts,
                        &elem_sub,
                        assign_op,
                        "1",
                        out,
                        indent,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                    return;
                }
                let inner_ts = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    inner,
                    None,
                );
                let op_s = if *op == UpdateOp::Inc { "++" } else { "--" };
                out.push_str(&format!("{pad}{inner_ts}{op_s};\n"));
            }

            UiExpr::Call {
                callee, args, span, ..
            } => {
                // 1. `fx.send(Port.op(a, b))` or `fx.request(Port.op(a), (r) => cbTx(d, r))`
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && fx_param == Some(obj_n.as_str())
                {
                    self.emit_fx_call(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        prop,
                        args,
                        out,
                        indent,
                    );
                    shapes_emitted.insert(format!("fx.{prop}"));
                    return;
                }

                // 2. Synchronous sub-transaction call `subTx(d)` / `subTx(d.slice, ...)` / `subTx(d.items[i], ...)`!
                if let Some(ResolvedSymbol::Tx(sub_tid)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    self.emit_sub_tx_call(
                        tid,
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        sub_tid,
                        args,
                        out,
                        indent,
                        saw_model_reuse,
                        shapes_emitted,
                    );
                    return;
                }

                // 2b. `perceus-ui/nav` draft helpers: `push(d.nav, r)`, `pop(d.nav)`, `replace(d.nav, r)`, `resetTo(d.nav, r)`
                if let Some(ResolvedSymbol::Helper(hid)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                    && self.prog.modules[self.prog.helpers[hid].module_id]
                        .logical_path
                        .ends_with("perceus-ui/nav.tsx")
                {
                    let hname = self.prog.helpers[hid].local_name.clone();
                    if matches!(hname.as_str(), "push" | "pop" | "replace" | "resetTo")
                        && let Some(UiCallArg::Expr(nav_arg)) = args.first()
                        && let Some(DraftLValue::StructField(nav_chain)) = self
                            .resolve_draft_lvalue(
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                nav_arg,
                            )
                    {
                        let mut stack_chain = nav_chain.clone();
                        stack_chain.push("stack".to_owned());
                        let mut index_chain = nav_chain.clone();
                        index_chain.push("index".to_owned());
                        let nav_ts = if nav_chain.is_empty() {
                            "_d".to_owned()
                        } else {
                            format!("_d.{}", nav_chain.join("."))
                        };
                        match hname.as_str() {
                            "push" => {
                                let _ = self.emit_linear_array_op_stmt(
                                    tid,
                                    mod_id,
                                    *span,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    &stack_chain,
                                    "push",
                                    &args[1..],
                                    None,
                                    out,
                                    indent,
                                    saw_model_reuse,
                                    shapes_emitted,
                                );
                                let uid = self.fresh_uid();
                                let idx_tmp = format!("__nav_idx_{uid}");
                                out.push_str(&format!(
                                    "{pad}const {idx_tmp} = ({nav_ts}.stack.length - 1);\n"
                                ));
                                self.emit_root_write_dirty(
                                    tid,
                                    &[ModelPath::Field(index_chain.clone())],
                                    out,
                                    indent,
                                );
                                let sp_rhs = self.build_merged_spread_expr(
                                    "_d",
                                    slice_type,
                                    &[(index_chain, idx_tmp)],
                                    shapes_emitted,
                                );
                                out.push_str(&format!("{pad}_d = {sp_rhs};\n"));
                                *saw_model_reuse = true;
                            }
                            "pop" => {
                                out.push_str(&format!("{pad}if ({nav_ts}.stack.length > 1) {{\n"));
                                let _ = self.emit_linear_array_op_stmt(
                                    tid,
                                    mod_id,
                                    *span,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    &stack_chain,
                                    "pop",
                                    &[],
                                    None,
                                    out,
                                    indent + 2,
                                    saw_model_reuse,
                                    shapes_emitted,
                                );
                                let uid = self.fresh_uid();
                                let idx_tmp = format!("__nav_idx_{uid}");
                                out.push_str(&format!(
                                    "{pad}  const {idx_tmp} = ({nav_ts}.stack.length - 1);\n"
                                ));
                                self.emit_root_write_dirty(
                                    tid,
                                    &[ModelPath::Field(index_chain.clone())],
                                    out,
                                    indent + 2,
                                );
                                let sp_rhs = self.build_merged_spread_expr(
                                    "_d",
                                    slice_type,
                                    &[(index_chain, idx_tmp)],
                                    shapes_emitted,
                                );
                                out.push_str(&format!("{pad}  _d = {sp_rhs};\n{pad}}}\n"));
                                *saw_model_reuse = true;
                            }
                            "replace" => {
                                if let Some(UiCallArg::Expr(route_arg)) = args.get(1) {
                                    let elem_ty = match self
                                        .layout
                                        .resolve_field_chain(slice_type, &stack_chain)
                                    {
                                        Some(ModelType::Array(e)) => *e,
                                        _ => ModelType::Number,
                                    };
                                    let val_ts = self.emit_tx_value_expr(
                                        mod_id,
                                        slice_type,
                                        record_rewrites,
                                        cursors,
                                        route_arg,
                                        Some(&elem_ty),
                                    );
                                    let idx_ts = format!("{nav_ts}.index");
                                    self.emit_array_elem_update(
                                        tid,
                                        slice_type,
                                        &stack_chain,
                                        &elem_ty,
                                        &idx_ts,
                                        &[],
                                        AssignOp::Assign,
                                        &val_ts,
                                        out,
                                        indent,
                                        saw_model_reuse,
                                        shapes_emitted,
                                    );
                                }
                            }
                            "resetTo" => {
                                let _ = self.emit_linear_array_op_stmt(
                                    tid,
                                    mod_id,
                                    *span,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    &stack_chain,
                                    "clear",
                                    &[],
                                    None,
                                    out,
                                    indent,
                                    saw_model_reuse,
                                    shapes_emitted,
                                );
                                let _ = self.emit_linear_array_op_stmt(
                                    tid,
                                    mod_id,
                                    *span,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    &stack_chain,
                                    "push",
                                    &args[1..],
                                    None,
                                    out,
                                    indent,
                                    saw_model_reuse,
                                    shapes_emitted,
                                );
                                self.emit_root_write_dirty(
                                    tid,
                                    &[ModelPath::Field(index_chain.clone())],
                                    out,
                                    indent,
                                );
                                let sp_rhs = self.build_merged_spread_expr(
                                    "_d",
                                    slice_type,
                                    &[(index_chain, "0".to_owned())],
                                    shapes_emitted,
                                );
                                out.push_str(&format!("{pad}_d = {sp_rhs};\n"));
                                *saw_model_reuse = true;
                            }
                            _ => {}
                        }
                        return;
                    }
                }

                // 3. Linear array operations `d.items.push(...)`, `removeWhere(...)`, `sortBy(...)`, `swap(...)`, etc.!
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && let Some(DraftLValue::StructField(arr_chain)) = self.resolve_draft_lvalue(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        object,
                    )
                    && self.emit_linear_array_op_stmt(
                        tid,
                        mod_id,
                        *span,
                        slice_type,
                        record_rewrites,
                        cursors,
                        &arr_chain,
                        prop,
                        args,
                        None,
                        out,
                        indent,
                        saw_model_reuse,
                        shapes_emitted,
                    )
                {
                    return;
                }

                // 4. `nextRandom(d)` standalone call
                if let Some(ResolvedSymbol::Intrinsic(IntrinsicKind::NextRandom)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    let uid = self.fresh_uid();
                    let nrv = format!("__nr_{uid}");
                    out.push_str(&format!(
                        "{pad}const {nrv} = ((_d.seed * 1664525 + 1013904223) >>> 0);\n"
                    ));
                    self.emit_root_write_dirty(
                        tid,
                        &[ModelPath::Field(vec!["seed".to_owned()])],
                        out,
                        indent,
                    );
                    let spread = self.build_merged_spread_expr(
                        "_d",
                        slice_type,
                        &[(vec!["seed".to_owned()], nrv)],
                        shapes_emitted,
                    );
                    out.push_str(&format!("{pad}_d = {spread};\n"));
                    *saw_model_reuse = true;
                    return;
                }

                let call_ts = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    expr,
                    None,
                );
                out.push_str(&format!("{pad}{call_ts};\n"));
            }

            _ => {
                let ets = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    expr,
                    None,
                );
                out.push_str(&format!("{pad}{ets};\n"));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_lower_moving_array_call(
        &mut self,
        tid: usize,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
        out: &mut String,
        indent: usize,
        saw_model_reuse: &mut bool,
        shapes_emitted: &mut BTreeSet<String>,
    ) -> Option<String> {
        let UiExpr::Call {
            callee, args, span, ..
        } = expr.peel_parens()
        else {
            return None;
        };
        let UiExpr::Member { object, prop, .. } = callee.peel_parens() else {
            return None;
        };
        if !matches!(prop.as_str(), "pop" | "shift" | "removeAt") {
            return None;
        }
        let Some(DraftLValue::StructField(arr_chain)) =
            self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, object)
        else {
            return None;
        };
        let uid = self.fresh_uid();
        let moved_var = format!("__moved_{uid}");
        self.emit_linear_array_op_stmt(
            tid,
            mod_id,
            *span,
            slice_type,
            record_rewrites,
            cursors,
            &arr_chain,
            prop,
            args,
            Some(&moved_var),
            out,
            indent,
            saw_model_reuse,
            shapes_emitted,
        );
        Some(moved_var)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_array_elem_update(
        &mut self,
        tid: usize,
        slice_type: &ModelType,
        arr_chain: &[String],
        elem_ty: &ModelType,
        idx_ts: &str,
        elem_sub: &[String],
        op: AssignOp,
        val_ts: &str,
        out: &mut String,
        indent: usize,
        saw_model_reuse: &mut bool,
        shapes_emitted: &mut BTreeSet<String>,
    ) {
        let pad = " ".repeat(indent);
        let uid = self.fresh_uid();
        let idx_var = format!("__ix_{uid}");
        let val_var = format!("__ev_{uid}");
        out.push_str(&format!("{pad}const {idx_var} = ({idx_ts}) | 0;\n"));
        out.push_str(&format!("{pad}const {val_var} = __pui_id({val_ts});\n"));

        self.emit_root_write_dirty(
            tid,
            &[ModelPath::ArrayElements(arr_chain.to_vec())],
            out,
            indent,
        );

        // Mark dirty-row buffer + element domain dirty mask!
        if let Some(&edom) = self.layout.elem_type_to_domain.get(elem_ty)
            && let Some(dom_plan) = self.dirty.domains.get(edom)
        {
            let p = ModelPath::Field(elem_sub.to_vec());
            let emask = dom_plan.write_mask_for(std::iter::once(&p));
            emit_set_dirty_words(out, edom, &emask, indent);
        }
        if let Some(&list_slot) = self.dirty_list_slots.get(arr_chain) {
            let elem_mask_w0 = self
                .layout
                .elem_type_to_domain
                .get(elem_ty)
                .and_then(|&edom| {
                    let p = ModelPath::Field(elem_sub.to_vec());
                    self.dirty
                        .domains
                        .get(edom)
                        .map(|d| d.write_mask_for(std::iter::once(&p)).words[0])
                })
                .unwrap_or(0x7FFF_FFFF);
            out.push_str(&format!(
                "{pad}__pui_markDirtyRow({list_slot}, {idx_var}, {elem_mask_w0});\n"
            ));
        }

        // Emit Perceus-qualified `arr.with(__ix, __pui_elem_helper(arr[__ix], __ev))`!
        let new_elem_expr = if elem_sub.is_empty() {
            match op.to_binary() {
                None => val_var,
                Some(bop) => {
                    let arr_acc = format_chain_access("_d", arr_chain);
                    let nel_var = format!("__nel_{uid}");
                    out.push_str(&format!(
                        "{pad}const {nel_var} = ({arr_acc}[{idx_var}] {} {val_var});\n",
                        bop.as_str()
                    ));
                    nel_var
                }
            }
        } else {
            let elem_ts = elem_ty.ts_type_str(&self.layout.structs);
            let hname = format!("__pui_elupd_{uid}");
            let cur_field = format_chain_access("_e", elem_sub);
            let rhs_in_h = match op.to_binary() {
                None => "__v".to_owned(),
                Some(bop) => format!("({cur_field} {} __v)", bop.as_str()),
            };
            let h_spread = self.build_merged_spread_expr(
                "_e",
                elem_ty,
                &[(elem_sub.to_vec(), rhs_in_h)],
                shapes_emitted,
            );
            self.helper_defs.push_str(&format!(
                "function {hname}(_e: {elem_ts}, __v: any): {elem_ts} {{\n  return {h_spread};\n}}\n"
            ));
            if elem_ty.is_non_scalar_heap() {
                self.ownership_obligations
                    .push((hname.clone(), 0, Span::default(), true));
            }
            if arr_chain.len() >= 2 {
                let depth = arr_chain.len() - 1;
                let parent_chain = arr_chain[..depth].to_vec();
                let arr_field = &arr_chain[depth];
                let parent_ty = self
                    .layout
                    .resolve_field_chain(slice_type, &parent_chain)
                    .unwrap_or_else(|| slice_type.clone());
                let parent_ts = parent_ty.ts_type_str(&self.layout.structs);
                let wname = format!("__pui_ewrap_{uid}");
                let inner_spread = self.build_single_field_override_spread(
                    "_p",
                    &parent_ty,
                    arr_field,
                    &format!("_p.{arr_field}.with(__idx, {hname}(_p.{arr_field}[__idx], __v))"),
                );
                self.helper_defs.push_str(&format!(
                    "function {wname}(_p: {parent_ts}, __idx: number, __v: any): {parent_ts} {{\n  return {inner_spread};\n}}\n"
                ));
                if parent_ty.is_non_scalar_heap() {
                    self.ownership_obligations
                        .push((wname.clone(), 0, Span::default(), true));
                }
                shapes_emitted.insert("array-with-in-place".to_owned());
                let parent_acc = format_chain_access("_d", &parent_chain);
                let outer = self.build_merged_spread_expr(
                    "_d",
                    slice_type,
                    &[(
                        parent_chain,
                        format!("{wname}({parent_acc}, {idx_var}, {val_var})"),
                    )],
                    shapes_emitted,
                );
                out.push_str(&format!("{pad}_d = {outer};\n"));
                *saw_model_reuse = true;
                return;
            }
            let arr_acc = format_chain_access("_d", arr_chain);
            format!("{hname}({arr_acc}[{idx_var}], {val_var})")
        };

        shapes_emitted.insert("array-with-in-place".to_owned());
        if arr_chain.is_empty() {
            out.push_str(&format!("{pad}_d = _d.with({idx_var}, {new_elem_expr});\n"));
        } else if arr_chain.len() == 1 {
            let f = &arr_chain[0];
            let outer = self.build_single_field_override_spread(
                "_d",
                slice_type,
                f,
                &format!("_d.{f}.with({idx_var}, {new_elem_expr})"),
            );
            out.push_str(&format!("{pad}_d = {outer};\n"));
        } else {
            let depth = arr_chain.len() - 1;
            let parent_chain = arr_chain[..depth].to_vec();
            let arr_field = &arr_chain[depth];
            let parent_ty = self
                .layout
                .resolve_field_chain(slice_type, &parent_chain)
                .unwrap_or_else(|| slice_type.clone());
            let parent_ts = parent_ty.ts_type_str(&self.layout.structs);
            let wname = format!("__pui_ewrap_{uid}");
            let inner_spread = self.build_single_field_override_spread(
                "_p",
                &parent_ty,
                arr_field,
                &format!("_p.{arr_field}.with(__idx, __v)"),
            );
            self.helper_defs.push_str(&format!(
                "function {wname}(_p: {parent_ts}, __idx: number, __v: any): {parent_ts} {{\n  return {inner_spread};\n}}\n"
            ));
            if parent_ty.is_non_scalar_heap() {
                self.ownership_obligations
                    .push((wname.clone(), 0, Span::default(), true));
            }
            let parent_acc = format_chain_access("_d", &parent_chain);
            let spread = self.build_merged_spread_expr(
                "_d",
                slice_type,
                &[(
                    parent_chain,
                    format!("{wname}({parent_acc}, {idx_var}, {new_elem_expr})"),
                )],
                shapes_emitted,
            );
            out.push_str(&format!("{pad}_d = {spread};\n"));
        }
        *saw_model_reuse = true;
    }

    fn build_single_field_override_spread(
        &self,
        base_expr: &str,
        _base_type: &ModelType,
        field: &str,
        field_val_expr: &str,
    ) -> String {
        format!("{{ ...{base_expr}, {field}: {field_val_expr} }}")
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn emit_linear_array_op_stmt(
        &mut self,
        tid: usize,
        mod_id: ModuleId,
        span: Span,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        arr_chain: &[String],
        op_name: &str,
        args: &[UiCallArg],
        capture_removed_into: Option<&str>,
        out: &mut String,
        indent: usize,
        saw_model_reuse: &mut bool,
        shapes_emitted: &mut BTreeSet<String>,
    ) -> bool {
        if !matches!(
            op_name,
            "push"
                | "pop"
                | "insert"
                | "removeAt"
                | "removeWhere"
                | "swap"
                | "move"
                | "clear"
                | "truncate"
                | "sortBy"
                | "shift"
                | "unshift"
                | "splice"
                | "reverse"
        ) {
            return false;
        }

        let pad = " ".repeat(indent);
        let arr_mty = self
            .layout
            .resolve_field_chain(slice_type, arr_chain)
            .unwrap_or_else(|| ModelType::Array(Box::new(ModelType::Number)));
        let elem_ty = match &arr_mty {
            ModelType::Array(e) => (**e).clone(),
            _ => ModelType::Number,
        };
        let arr_ts = arr_mty.ts_type_str(&self.layout.structs);
        let elem_ts = elem_ty.ts_type_str(&self.layout.structs);
        let arr_access = format_chain_access("_d", arr_chain);
        let uid = self.fresh_uid();

        let is_e4_in_place = matches!(
            (op_name, args.len()),
            ("push", 1) | ("insert", 2) | ("swap", 2) | ("clear", _) | ("truncate", 1)
        );
        if !is_e4_in_place {
            // Record length-changing / reordering array op that still copies in `UiBuildReport` (`implementation.md` 2.8)
            let ui_sp = self.prog.span_of(mod_id, span);
            self.copying_array_ops.push(CopyingArrayOpRecord {
                tx_name: self.prog.txs[tid].local_name.clone(),
                operation: format!("{}.{op_name}", arr_chain.join(".")),
                file: ui_sp.file,
                line: ui_sp.start_line,
                col: ui_sp.start_col,
            });
        }
        shapes_emitted.insert(format!("linear-array-{op_name}"));

        // Generate a dedicated closure-free helper `function __pui_arrop_<uid>(_a: T[], ...): T[]`
        let hname = format!("__pui_arrop_{uid}");
        let mut h_params = vec![format!("_a: {arr_ts}")];
        let mut h_call_args = Vec::new();
        let mut pre_eval = String::new();

        match op_name {
            "push" | "unshift" => {
                for (ai, arg) in args.iter().enumerate() {
                    if let UiCallArg::Expr(ae) = arg {
                        let v_ts = self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            ae,
                            Some(&elem_ty),
                        );
                        let tmp = format!("__ap_{uid}_{ai}");
                        pre_eval.push_str(&format!(
                            "{pad}const {tmp}: {elem_ts} = __pui_id({v_ts});\n"
                        ));
                        h_params.push(format!("__v{ai}: {elem_ts}"));
                        h_call_args.push(tmp);
                    }
                }
                let h_body = if op_name == "push" && h_call_args.len() == 1 {
                    "  return [..._a, __v0];\n".to_owned()
                } else {
                    let mut body = format!("  const __n = _a.length, __out: {arr_ts} = [];\n");
                    if op_name == "unshift" {
                        for ai in 0..h_call_args.len() {
                            body.push_str(&format!("  __out.push(__v{ai});\n"));
                        }
                    }
                    body.push_str("  for (let __i = 0; __i < __n; __i++) __out.push(_a[__i]);\n");
                    if op_name == "push" {
                        for ai in 0..h_call_args.len() {
                            body.push_str(&format!("  __out.push(__v{ai});\n"));
                        }
                    }
                    body.push_str("  return __out;\n");
                    body
                };
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "pop" | "shift" => {
                let mut h_body = format!(
                    "  const __n = _a.length, __out: {arr_ts} = [];\n  if (__n === 0) {{ __pui_last_removed = undefined; return __out; }}\n"
                );
                if op_name == "pop" {
                    h_body.push_str(
                        "  for (let __i = 0; __i < __n - 1; __i++) __out.push(_a[__i]);\n  __pui_last_removed = _a[__n - 1];\n",
                    );
                } else {
                    h_body.push_str(
                        "  __pui_last_removed = _a[0];\n  for (let __i = 1; __i < __n; __i++) __out.push(_a[__i]);\n",
                    );
                }
                h_body.push_str("  return __out;\n");
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "insert" => {
                if args.len() >= 2
                    && let (UiCallArg::Expr(ie), UiCallArg::Expr(ve)) = (&args[0], &args[1])
                {
                    let idx_s = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        ie,
                        None,
                    );
                    let val_s = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        ve,
                        Some(&elem_ty),
                    );
                    let ti = format!("__ins_i_{uid}");
                    let tv = format!("__ins_v_{uid}");
                    pre_eval.push_str(&format!(
                        "{pad}const {ti} = Math.max(0, ({idx_s}) | 0);\n{pad}const {tv}: {elem_ts} = __pui_id({val_s});\n"
                    ));
                    h_params.push("__idx: number".to_owned());
                    h_params.push(format!("__val: {elem_ts}"));
                    h_call_args.push(ti);
                    h_call_args.push(tv);
                }
                let h_body = if h_call_args.len() == 2 {
                    "  return _a.toSpliced(__idx, 0, __val);\n".to_owned()
                } else {
                    format!(
                        "  const __n = _a.length, __out: {arr_ts} = [];\n  for (let __i = 0; __i < __n; __i++) __out.push(_a[__i]);\n  return __out;\n"
                    )
                };
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "removeAt" => {
                if let Some(UiCallArg::Expr(ie)) = args.first() {
                    let idx_s = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        ie,
                        None,
                    );
                    let ti = format!("__rm_i_{uid}");
                    pre_eval.push_str(&format!("{pad}const {ti} = ({idx_s}) | 0;\n"));
                    h_params.push("__idx: number".to_owned());
                    h_call_args.push(ti);
                }
                let h_body = format!(
                    "  const __n = _a.length, __out: {arr_ts} = [];\n  __pui_last_removed = undefined;\n  for (let __i = 0; __i < __n; __i++) {{\n    if (__i === __idx) __pui_last_removed = _a[__i];\n    else __out.push(_a[__i]);\n  }}\n  return __out;\n"
                );
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "removeWhere" => {
                // Expand inline predicate `(it, idx) => cond` directly into the loop with ZERO closures!
                let (item_var, idx_var, pred_expr, captured_scalars) = self
                    .expand_inline_array_arrow(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        args.first(),
                        "__it",
                        "__i",
                    );
                for (ci, (cname, cexpr)) in captured_scalars.iter().enumerate() {
                    let tmp = format!("__rw_c_{uid}_{ci}");
                    pre_eval.push_str(&format!("{pad}const {tmp} = __pui_id({cexpr});\n"));
                    h_params.push(format!("{cname}: any"));
                    h_call_args.push(tmp);
                }
                let h_body = format!(
                    "  const __n = _a.length, __out: {arr_ts} = [];\n  for (let {idx_var} = 0; {idx_var} < __n; {idx_var}++) {{\n    const {item_var} = _a[{idx_var}];\n    if (!({pred_expr})) __out.push({item_var});\n  }}\n  return __out;\n"
                );
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "sortBy" => {
                // Stable insertion sort expanding inline key arrow `(it) => it.priority` with ZERO closures!
                let (item_var, _, key_expr, captured_scalars) = self.expand_inline_array_arrow(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    args.first(),
                    "__it",
                    "__ki",
                );
                for (ci, (cname, cexpr)) in captured_scalars.iter().enumerate() {
                    let tmp = format!("__sb_c_{uid}_{ci}");
                    pre_eval.push_str(&format!("{pad}const {tmp} = __pui_id({cexpr});\n"));
                    h_params.push(format!("{cname}: any"));
                    h_call_args.push(tmp);
                }
                let h_body = format!(
                    "  const __n = _a.length, __out: {arr_ts} = [];\n  const __keys: any[] = [];\n  for (let __i = 0; __i < __n; __i++) {{\n    const {item_var} = _a[__i];\n    __out.push({item_var});\n    __keys.push({key_expr});\n  }}\n  for (let __i = 1; __i < __n; __i++) {{\n    const __cur = __out[__i], __ck = __keys[__i];\n    let __j = __i - 1;\n    while (__j >= 0 && __keys[__j] > __ck) {{\n      __out[__j + 1] = __out[__j];\n      __keys[__j + 1] = __keys[__j];\n      __j--;\n    }}\n    __out[__j + 1] = __cur;\n    __keys[__j + 1] = __ck;\n  }}\n  return __out;\n"
                );
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "swap" => {
                if args.len() >= 2
                    && let (UiCallArg::Expr(a0), UiCallArg::Expr(a1)) = (&args[0], &args[1])
                {
                    let i_ts = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        a0,
                        None,
                    );
                    let j_ts = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        a1,
                        None,
                    );
                    let ti = format!("__sw_i_{uid}");
                    let tj = format!("__sw_j_{uid}");
                    pre_eval.push_str(&format!(
                        "{pad}const {ti} = ({i_ts}) | 0, {tj} = ({j_ts}) | 0;\n"
                    ));
                    h_params.push("__i: number".to_owned());
                    h_params.push("__j: number".to_owned());
                    h_call_args.push(ti);
                    h_call_args.push(tj);
                }
                let h_body = "  return _a.with(__i, _a[__j]).with(__j, _a[__i]);\n";
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "move" => {
                if args.len() >= 2
                    && let (UiCallArg::Expr(fe), UiCallArg::Expr(te)) = (&args[0], &args[1])
                {
                    let f_s = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        fe,
                        None,
                    );
                    let t_s = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        te,
                        None,
                    );
                    let tf = format!("__mv_f_{uid}");
                    let tt = format!("__mv_t_{uid}");
                    pre_eval.push_str(&format!(
                        "{pad}const {tf} = ({f_s}) | 0, {tt} = ({t_s}) | 0;\n"
                    ));
                    h_params.push("__from: number".to_owned());
                    h_params.push("__to: number".to_owned());
                    h_call_args.push(tf);
                    h_call_args.push(tt);
                }
                let h_body = format!(
                    "  const __n = _a.length, __out: {arr_ts} = [];\n  if (__from < 0 || __from >= __n || __to < 0 || __to >= __n || __from === __to) {{\n    for (let __i = 0; __i < __n; __i++) __out.push(_a[__i]);\n    return __out;\n  }}\n  const __picked = _a[__from];\n  const __tmp: {arr_ts} = [];\n  for (let __i = 0; __i < __n; __i++) if (__i !== __from) __tmp.push(_a[__i]);\n  for (let __i = 0; __i < __tmp.length; __i++) {{\n    if (__i === __to) __out.push(__picked);\n    __out.push(__tmp[__i]);\n  }}\n  if (__to >= __tmp.length) __out.push(__picked);\n  return __out;\n"
                );
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "clear" => {
                let h_body = "  return _a.slice(0, 0);\n";
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "truncate" => {
                if let Some(UiCallArg::Expr(ne)) = args.first() {
                    let n_s = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        ne,
                        None,
                    );
                    let tn = format!("__tr_n_{uid}");
                    pre_eval.push_str(&format!("{pad}const {tn} = Math.max(0, ({n_s}) | 0);\n"));
                    h_params.push("__lim: number".to_owned());
                    h_call_args.push(tn);
                }
                let h_body = if h_call_args.len() == 1 {
                    "  return _a.slice(0, __lim);\n".to_owned()
                } else {
                    "  return _a.slice(0, 0);\n".to_owned()
                };
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "reverse" => {
                let h_body = format!(
                    "  const __n = _a.length, __out: {arr_ts} = [];\n  for (let __i = __n - 1; __i >= 0; __i--) __out.push(_a[__i]);\n  return __out;\n"
                );
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            "splice" => {
                let start_s = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => Some(self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            e,
                            None,
                        )),
                        _ => None,
                    })
                    .unwrap_or_else(|| "0".to_owned());
                let del_s = args
                    .get(1)
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => Some(self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            e,
                            None,
                        )),
                        _ => None,
                    })
                    .unwrap_or_else(|| "2147483647".to_owned());
                let ts = format!("__sp_s_{uid}");
                let td = format!("__sp_d_{uid}");
                pre_eval.push_str(&format!(
                    "{pad}const {ts} = ({start_s}) | 0, {td} = ({del_s}) | 0;\n"
                ));
                h_params.push("__st: number".to_owned());
                h_params.push("__dc: number".to_owned());
                h_call_args.push(ts);
                h_call_args.push(td);
                let mut ins_push = String::new();
                for (ii, arg) in args.iter().skip(2).enumerate() {
                    if let UiCallArg::Expr(ie) = arg {
                        let iv = self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            ie,
                            Some(&elem_ty),
                        );
                        let tv = format!("__sp_v_{uid}_{ii}");
                        pre_eval
                            .push_str(&format!("{pad}const {tv}: {elem_ts} = __pui_id({iv});\n"));
                        h_params.push(format!("__iv{ii}: {elem_ts}"));
                        h_call_args.push(tv);
                        ins_push.push_str(&format!("  __out.push(__iv{ii});\n"));
                    }
                }
                let h_body = format!(
                    "  const __n = _a.length, __out: {arr_ts} = [];\n  const __at = __st < 0 ? (__n + __st < 0 ? 0 : __n + __st) : (__st > __n ? __n : __st);\n  const __end = __at + (__dc < 0 ? 0 : __dc);\n  for (let __i = 0; __i < __at; __i++) __out.push(_a[__i]);\n{ins_push}  for (let __i = __end; __i < __n; __i++) __out.push(_a[__i]);\n  return __out;\n"
                );
                self.helper_defs.push_str(&format!(
                    "function {hname}({}): {arr_ts} {{\n{h_body}}}\n",
                    h_params.join(", ")
                ));
            }
            _ => return false,
        }

        out.push_str(&pre_eval);
        self.emit_root_write_dirty(
            tid,
            &[
                ModelPath::ArrayStructure(arr_chain.to_vec()),
                ModelPath::ArrayElements(arr_chain.to_vec()),
            ],
            out,
            indent,
        );
        if arr_chain.is_empty() {
            let full_call_args = std::iter::once(arr_access)
                .chain(h_call_args)
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("{pad}_d = {hname}({full_call_args});\n"));
        } else {
            // Peel struct path `d.items` or `d.nav.stack` via 1-level linear struct helpers where
            // the innermost struct helper pre-binds `const __sub = hname(_p.field, ...);` BEFORE
            // `return { ..._p, field: __sub };`, ensuring every struct helper has `unit_perceus_unique = true`
            // and outer transactions consume `_d` cleanly via `linear_calls` / `NestedFieldUpdate::LinearCall`!
            let mut cur_fn = hname;
            let extra_sig = h_params[1..].join(", ");
            let extra_fwd = h_params[1..]
                .iter()
                .map(|p| p.split(':').next().unwrap_or("").trim().to_owned())
                .collect::<Vec<_>>();
            let extra_sig_tail = if extra_sig.is_empty() {
                String::new()
            } else {
                format!(", {extra_sig}")
            };
            let extra_fwd_tail = if extra_fwd.is_empty() {
                String::new()
            } else {
                format!(", {}", extra_fwd.join(", "))
            };
            let call_args_tail = if h_call_args.is_empty() {
                String::new()
            } else {
                format!(", {}", h_call_args.join(", "))
            };

            let innermost_depth = arr_chain.len() - 1;
            let stop_depth = usize::from(arr_chain.len() >= 2 && extra_fwd.len() < 8);
            for depth in (stop_depth..=innermost_depth).rev() {
                let parent_ty = self
                    .layout
                    .resolve_field_chain(slice_type, &arr_chain[..depth])
                    .unwrap_or_else(|| slice_type.clone());
                let parent_ts = parent_ty.ts_type_str(&self.layout.structs);
                let field_name = &arr_chain[depth];
                let wrap_uid = self.fresh_uid();
                let wrap_fn = format!("__pui_arrwrap_{wrap_uid}");
                if 1 + extra_fwd.len() > 8 {
                    let inner_spread = self.build_merged_spread_expr(
                        "_p",
                        &parent_ty,
                        &[(vec![field_name.clone()], "__sub".to_owned())],
                        shapes_emitted,
                    );
                    self.helper_defs.push_str(&format!(
                        "function {wrap_fn}(_p: {parent_ts}{extra_sig_tail}): {parent_ts} {{\n  const __sub = {cur_fn}(_p.{field_name}{extra_fwd_tail});\n  return {inner_spread};\n}}\n"
                    ));
                } else {
                    let inner_spread = self.build_merged_spread_expr(
                        "_p",
                        &parent_ty,
                        &[(
                            vec![field_name.clone()],
                            format!("{cur_fn}(_p.{field_name}{extra_fwd_tail})"),
                        )],
                        shapes_emitted,
                    );
                    self.helper_defs.push_str(&format!(
                        "function {wrap_fn}(_p: {parent_ts}{extra_sig_tail}): {parent_ts} {{\n  return {inner_spread};\n}}\n"
                    ));
                }
                if parent_ty.is_non_scalar_heap() {
                    self.ownership_obligations
                        .push((wrap_fn.clone(), mod_id, span, true));
                }
                cur_fn = wrap_fn;
            }

            if stop_depth == 0 {
                if h_call_args.len() < 8 {
                    out.push_str(&format!("{pad}_d = {cur_fn}(_d{call_args_tail});\n"));
                } else {
                    let tmp_uid = self.fresh_uid();
                    let next_tmp = format!("__arr_next_{tmp_uid}");
                    let top_field = &arr_chain[0];
                    out.push_str(&format!(
                        "{pad}const {next_tmp} = {cur_fn}(_d{call_args_tail});\n{pad}_d = {next_tmp};\n"
                    ));
                    let _ = top_field;
                }
            } else {
                let top_field = &arr_chain[0];
                let spread = self.build_merged_spread_expr(
                    "_d",
                    slice_type,
                    &[(
                        vec![top_field.clone()],
                        format!("{cur_fn}(_d.{top_field}{call_args_tail})"),
                    )],
                    shapes_emitted,
                );
                out.push_str(&format!("{pad}_d = {spread};\n"));
            }
        }
        if let Some(mv) = capture_removed_into {
            out.push_str(&format!("{pad}const {mv}: {elem_ts} = __pui_last_removed;\n{pad}__pui_last_removed = undefined;\n"));
        }
        *saw_model_reuse = true;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_inline_array_arrow(
        &self,
        mod_id: ModuleId,
        _slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        _cursors: &BTreeMap<String, CursorTarget>,
        arg: Option<&UiCallArg>,
        default_item: &str,
        default_idx: &str,
    ) -> (String, String, String, Vec<(String, String)>) {
        let Some(UiCallArg::Expr(e)) = arg else {
            return (
                default_item.to_owned(),
                default_idx.to_owned(),
                "false".to_owned(),
                Vec::new(),
            );
        };
        let UiExpr::Arrow { params, body, .. } = e.peel_parens() else {
            return (
                default_item.to_owned(),
                default_idx.to_owned(),
                "false".to_owned(),
                Vec::new(),
            );
        };
        let item_var = params
            .first()
            .and_then(crate::engine::compiler::ui::ast::UiParam::ident_name)
            .unwrap_or(default_item)
            .to_owned();
        let idx_var = params
            .get(1)
            .and_then(crate::engine::compiler::ui::ast::UiParam::ident_name)
            .unwrap_or(default_idx)
            .to_owned();

        let body_expr = match body {
            UiArrowBody::Expr(be) => Some(be.as_ref()),
            UiArrowBody::Block(bs) => bs.iter().find_map(|s| match s {
                UiStmt::Return(Some(re), _) => Some(re),
                _ => None,
            }),
        };
        let Some(be) = body_expr else {
            return (item_var, idx_var, "false".to_owned(), Vec::new());
        };

        // Collect free local scalar identifiers referenced inside `be` so we pass them as arguments (no closure!)
        let mut free_idents = BTreeSet::new();
        collect_free_idents_in_expr(self.prog, mod_id, be, &mut free_idents);
        free_idents.remove(&item_var);
        free_idents.remove(&idx_var);

        let mut captures = Vec::new();
        let mut local_renames = BTreeMap::new();
        for fi in free_idents {
            if record_rewrites.contains_key(&fi) {
                continue;
            }
            let cap_param = format!("__cap_{fi}");
            local_renames.insert(fi.clone(), cap_param.clone());
            captures.push((cap_param, fi));
        }
        // Also pass flattened record fields if referenced!
        for (rec_name, fmap) in record_rewrites {
            for flat_var in fmap.values() {
                let cap_param = format!("__cap_{flat_var}");
                local_renames.insert(flat_var.clone(), cap_param.clone());
                captures.push((cap_param, flat_var.clone()));
            }
            let _ = rec_name;
        }

        let rendered = emit_expr_with_record_and_renames(
            self.prog,
            self.layout,
            mod_id,
            be,
            record_rewrites,
            &local_renames,
        );
        (item_var, idx_var, rendered, captures)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_sub_tx_call(
        &mut self,
        tid: usize,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        sub_tid: usize,
        args: &[UiCallArg],
        out: &mut String,
        indent: usize,
        saw_model_reuse: &mut bool,
        shapes_emitted: &mut BTreeSet<String>,
    ) {
        let pad = " ".repeat(indent);
        let sub_fn = format!(
            "__pui_tx_{}_{}",
            sub_tid,
            sanitize_ident(&self.prog.txs[sub_tid].local_name)
        );
        let Some(UiCallArg::Expr(target_arg)) = args.first() else {
            return;
        };

        // Flatten remaining arguments according to `sub_tid`'s parameter shapes!
        let mut flat_arg_exprs = Vec::new();
        let sub_arg_params = self.prog.txs[sub_tid].arg_params.clone();
        for (ai, sp) in sub_arg_params.iter().enumerate() {
            let Some(UiCallArg::Expr(call_e)) = args.get(ai + 1) else {
                break;
            };
            if let Some(pty) = &sp.ty
                && let Some(FlatArgShape::Record(fields)) =
                    classify_flat_arg_type(self.prog, self.prog.txs[sub_tid].module_id, pty)
            {
                let uid = self.fresh_uid();
                let rec_tmp = format!("__subrec_{uid}");
                let rec_ts = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    call_e,
                    None,
                );
                out.push_str(&format!("{pad}const {rec_tmp} = __pui_id({rec_ts});\n"));
                for (fname, _) in fields {
                    flat_arg_exprs.push(format!("{rec_tmp}.{fname}"));
                }
            } else {
                let ats = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    call_e,
                    None,
                );
                let uid = self.fresh_uid();
                let atmp = format!("__suba_{uid}");
                out.push_str(&format!("{pad}const {atmp} = __pui_id({ats});\n"));
                flat_arg_exprs.push(atmp);
            }
        }

        // Spillover past 7 scalar args
        for (si, overflow) in flat_arg_exprs.iter().enumerate().skip(7) {
            let slot = si - 7;
            out.push_str(&format!(
                "{pad}if (typeof {overflow} === \"string\") __PUI_TX_OSTR[{slot}] = {overflow}; else __PUI_TX_ONUM[{slot}] = +({overflow});\n"
            ));
        }
        let reg_tail: String = flat_arg_exprs
            .iter()
            .take(7)
            .map(|s| format!(", {s}"))
            .collect();

        match self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, target_arg) {
            Some(DraftLValue::StructField(chain)) if chain.is_empty() => {
                shapes_emitted.insert("sub-tx-direct".to_owned());
                let sub_writes: Vec<ModelPath> = self.summaries.txs[sub_tid]
                    .all_writes()
                    .into_iter()
                    .collect();
                self.emit_root_write_dirty(tid, &sub_writes, out, indent);
                out.push_str(&format!("{pad}_d = {sub_fn}(_d{reg_tail});\n"));
                *saw_model_reuse = true;
            }
            Some(DraftLValue::StructField(chain)) => {
                shapes_emitted.insert("sub-tx-nested".to_owned());
                let mut sub_writes = Vec::new();
                for wp in self.summaries.txs[sub_tid].all_writes() {
                    let mut pfx = chain.clone();
                    match wp {
                        ModelPath::Field(f) => {
                            pfx.extend(f);
                            sub_writes.push(ModelPath::Field(pfx));
                        }
                        ModelPath::ArrayStructure(a) => {
                            pfx.extend(a);
                            sub_writes.push(ModelPath::ArrayStructure(pfx));
                        }
                        ModelPath::ArrayElements(a) => {
                            pfx.extend(a);
                            sub_writes.push(ModelPath::ArrayElements(pfx));
                        }
                        ModelPath::Buffer(b) => sub_writes.push(ModelPath::Buffer(b)),
                    }
                }
                self.emit_root_write_dirty(tid, &sub_writes, out, indent);
                let slice_acc = format_chain_access("_d", &chain);
                let spread = self.build_merged_spread_expr(
                    "_d",
                    slice_type,
                    &[(chain, format!("{sub_fn}({slice_acc}{reg_tail})"))],
                    shapes_emitted,
                );
                out.push_str(&format!("{pad}_d = {spread};\n"));
                *saw_model_reuse = true;
            }
            Some(DraftLValue::ArrayElem {
                arr_chain,
                idx_ts,
                elem_sub,
            }) if elem_sub.is_empty() => {
                shapes_emitted.insert("sub-tx-array-elem".to_owned());
                self.emit_root_write_dirty(
                    tid,
                    &[ModelPath::ArrayElements(arr_chain.clone())],
                    out,
                    indent,
                );
                let uid = self.fresh_uid();
                let iv = format!("__stx_i_{uid}");
                out.push_str(&format!("{pad}const {iv} = ({idx_ts}) | 0;\n"));
                if let Some(&list_slot) = self.dirty_list_slots.get(&arr_chain) {
                    out.push_str(&format!(
                        "{pad}__pui_markDirtyRow({list_slot}, {iv}, 2147483647);\n"
                    ));
                }
                let arr_acc = format_chain_access("_d", &arr_chain);
                let with_expr =
                    format!("{arr_acc}.with({iv}, {sub_fn}({arr_acc}[{iv}]{reg_tail}))");
                if arr_chain.is_empty() {
                    out.push_str(&format!("{pad}_d = {with_expr};\n"));
                } else {
                    let spread = self.build_merged_spread_expr(
                        "_d",
                        slice_type,
                        &[(arr_chain, with_expr)],
                        shapes_emitted,
                    );
                    out.push_str(&format!("{pad}_d = {spread};\n"));
                }
                *saw_model_reuse = true;
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_fx_call(
        &mut self,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        method: &str,
        args: &[UiCallArg],
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let Some(UiCallArg::Expr(cmd_expr)) = args.first() else {
            return;
        };
        let UiExpr::Call {
            callee: op_callee,
            args: op_args,
            ..
        } = cmd_expr.peel_parens()
        else {
            return;
        };
        let UiExpr::Member {
            object: port_obj,
            prop: op_name,
            ..
        } = op_callee.peel_parens()
        else {
            return;
        };
        let Some(ResolvedSymbol::Port(pid)) = self.prog.resolve_member_symbol(mod_id, port_obj)
        else {
            return;
        };
        let port = self.prog.ports[pid].clone();
        let Some(member) = port.members.iter().find(|m| m.name == *op_name).cloned() else {
            return;
        };

        let mut arg_exprs = Vec::new();
        for a in op_args {
            if let UiCallArg::Expr(ae) = a {
                arg_exprs.push(self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    ae,
                    None,
                ));
            }
        }
        let args_arr = format!("[{}]", arg_exprs.join(", "));

        if method == "send" && member.kind == PortMemberKind::Command {
            out.push_str(&format!(
                "{pad}__pui_pushCmd({}, {}, -1, -1, 0, \"\", 0, {args_arr});\n",
                port.port_id, member.op_index
            ));
        } else if method == "request"
            && member.kind == PortMemberKind::Request
            && let Some(UiCallArg::Expr(cb_expr)) = args.get(1)
        {
            // Hoist `(r) => loaded(m, r)` into a static request-callback descriptor!
            if let Some((cb_id, lens_expr)) = self.register_request_callback(
                mod_id,
                slice_type,
                record_rewrites,
                cursors,
                cb_expr,
            ) {
                out.push_str(&format!(
                    "{pad}__pui_pushReq({}, {}, {cb_id}, {lens_expr}, {args_arr});\n",
                    port.port_id, member.op_index
                ));
            }
        }
    }

    fn register_request_callback(
        &mut self,
        mod_id: ModuleId,
        _slice_type: &ModelType,
        _record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        _cursors: &BTreeMap<String, CursorTarget>,
        cb_expr: &UiExpr,
    ) -> Option<(u16, String)> {
        let UiExpr::Arrow { body, .. } = cb_expr.peel_parens() else {
            return None;
        };
        let call = match body {
            UiArrowBody::Expr(e) => Some(e.peel_parens()),
            UiArrowBody::Block(bs) => bs.iter().find_map(|s| match s {
                UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) => Some(e.peel_parens()),
                _ => None,
            }),
        }?;
        let UiExpr::Call { callee, .. } = call else {
            return None;
        };
        let Some(ResolvedSymbol::Tx(target_tx_id)) =
            self.prog.resolve_member_symbol(mod_id, callee)
        else {
            return None;
        };
        let result_record_fields = self.prog.txs[target_tx_id]
            .arg_params
            .first()
            .and_then(|p| p.ty.as_ref())
            .and_then(|t| {
                classify_flat_arg_type(self.prog, self.prog.txs[target_tx_id].module_id, t)
            })
            .and_then(|sh| match sh {
                FlatArgShape::Record(fields) => Some(fields),
                _ => None,
            });

        let cb_id = self.request_callbacks.len() as u16;
        self.request_callbacks.push(RequestCallbackDescriptor {
            cb_id,
            target_tx_id,
            result_record_fields,
        });
        // Current active step message's `(lens, rowKey, rowHint)` are stored in `__pui_cur_lens`, etc.!
        Some((
            cb_id,
            "__pui_cur_lens, __pui_cur_rk_num, __pui_cur_rk_str, __pui_cur_hint".to_owned(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_resolve_cursor_init(
        &mut self,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
        out: &mut String,
        indent: usize,
    ) -> Option<CursorTarget> {
        match self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, expr)? {
            DraftLValue::StructField(chain) => Some(CursorTarget::Struct(chain)),
            DraftLValue::ArrayElem {
                arr_chain,
                idx_ts,
                elem_sub,
            } if elem_sub.is_empty() => {
                let pad = " ".repeat(indent);
                let uid = self.fresh_uid();
                let iv = format!("__cur_i_{uid}");
                out.push_str(&format!("{pad}const {iv} = ({idx_ts}) | 0;\n"));
                Some(CursorTarget::ArrayElem {
                    arr_chain,
                    idx_var: iv,
                })
            }
            _ => None,
        }
    }

    fn resolve_draft_lvalue(
        &mut self,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
    ) -> Option<DraftLValue> {
        match expr.peel_parens() {
            UiExpr::Ident(name, _) => match cursors.get(name)? {
                CursorTarget::Struct(ch) => Some(DraftLValue::StructField(ch.clone())),
                CursorTarget::ArrayElem { arr_chain, idx_var } => Some(DraftLValue::ArrayElem {
                    arr_chain: arr_chain.clone(),
                    idx_ts: idx_var.clone(),
                    elem_sub: Vec::new(),
                }),
            },
            UiExpr::Member { object, prop, .. } => {
                match self.resolve_draft_lvalue(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    object,
                )? {
                    DraftLValue::StructField(mut ch) => {
                        ch.push(prop.clone());
                        Some(DraftLValue::StructField(ch))
                    }
                    DraftLValue::ArrayElem {
                        arr_chain,
                        idx_ts,
                        mut elem_sub,
                    } => {
                        elem_sub.push(prop.clone());
                        Some(DraftLValue::ArrayElem {
                            arr_chain,
                            idx_ts,
                            elem_sub,
                        })
                    }
                }
            }
            UiExpr::Index { object, index, .. } => {
                if let DraftLValue::StructField(arr_chain) =
                    self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, object)?
                {
                    let idx_ts = self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        index,
                        None,
                    );
                    Some(DraftLValue::ArrayElem {
                        arr_chain,
                        idx_ts,
                        elem_sub: Vec::new(),
                    })
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Emit a branch condition in a `tx` body.
    /// Notice: if `cond` reads a non-primitive string/nullable/union field on `_d` when `_d` is a heap tree,
    /// wrapping the read in a pure 1-line borrowing helper `__pui_txrd_K(_d, ...)` ensures `TREE_PARAM0`
    /// stays `true` even on pre-E13 `perceus.rs`!
    fn emit_tx_cond_expr(
        &mut self,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
    ) -> String {
        self.emit_tx_value_expr(mod_id, slice_type, record_rewrites, cursors, expr, None)
    }

    #[allow(clippy::too_many_lines)]
    fn emit_tx_value_expr(
        &mut self,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
        expected: Option<&ModelType>,
    ) -> String {
        // 1. Check flattened record parameter field read `r.ok` -> `r__ok` (or 2-level `r.value.hour` -> `r__value_hour`)!
        if let UiExpr::Member { object, prop, .. } = expr.peel_parens() {
            if let UiExpr::Ident(obj_n, _) = object.peel_parens()
                && let Some(fmap) = record_rewrites.get(obj_n)
                && let Some(flat_var) = fmap.get(prop)
            {
                return flat_var.clone();
            }
            if let UiExpr::Member {
                object: inner_obj,
                prop: inner_prop,
                ..
            } = object.peel_parens()
                && let UiExpr::Ident(obj_n, _) = inner_obj.peel_parens()
                && let Some(fmap) = record_rewrites.get(obj_n)
                && let Some(flat_var) = fmap.get(&format!("{inner_prop}.{prop}"))
            {
                return flat_var.clone();
            }
        }

        // 2. Check draft cursor read `d.nextId`, `it.done` -> `_d.nextId`, `_d.items[__idx].done`!
        if let Some(lv) =
            self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, expr)
        {
            return match lv {
                DraftLValue::StructField(ch) => format_chain_access("_d", &ch),
                DraftLValue::ArrayElem {
                    arr_chain,
                    idx_ts,
                    elem_sub,
                } => {
                    let arr_s = format_chain_access("_d", &arr_chain);
                    format_chain_access(&format!("{arr_s}[{idx_ts}]"), &elem_sub)
                }
            };
        }

        match expr {
            UiExpr::Null(_) => "null".to_owned(),
            UiExpr::Undefined(_) => "undefined".to_owned(),
            UiExpr::This(_) => "this".to_owned(),
            UiExpr::Bool(b, _) => b.to_string(),
            UiExpr::Number(_, raw, _) => raw.clone(),
            UiExpr::String(s, _) => quote_js_str(s),
            UiExpr::RegExp { pattern, flags, .. } => format!("/{pattern}/{flags}"),
            UiExpr::Template { head, parts, .. } => {
                let mut out = String::from("`");
                push_tpl_escaped(&mut out, head);
                for (pe, tail) in parts {
                    out.push_str("${");
                    out.push_str(&self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        pe,
                        None,
                    ));
                    out.push('}');
                    push_tpl_escaped(&mut out, tail);
                }
                out.push('`');
                out
            }
            UiExpr::Ident(name, _) => match self.prog.resolve_value(mod_id, name) {
                Some(ResolvedSymbol::Buffer(bid)) => self.prog.buffers[bid].mangled_name.clone(),
                Some(ResolvedSymbol::Const(cid)) => self.prog.consts[cid].mangled_name.clone(),
                Some(ResolvedSymbol::Helper(hid)) => self.prog.helpers[hid].mangled_name.clone(),
                _ => name.clone(),
            },
            UiExpr::Paren(inner, _) => format!(
                "({})",
                self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    inner,
                    expected
                )
            ),
            UiExpr::NonNull(inner, _) | UiExpr::TypeAs { expr: inner, .. } => self
                .emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    inner,
                    expected,
                ),
            UiExpr::Unary {
                op, expr: inner, ..
            } => format!(
                "({}{})",
                op.as_str(),
                self.emit_tx_value_expr(mod_id, slice_type, record_rewrites, cursors, inner, None)
            ),
            UiExpr::Binary {
                op, left, right, ..
            } => format!(
                "({} {} {})",
                self.emit_tx_value_expr(mod_id, slice_type, record_rewrites, cursors, left, None),
                op.as_str(),
                self.emit_tx_value_expr(mod_id, slice_type, record_rewrites, cursors, right, None)
            ),
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => format!(
                "({} ? {} : {})",
                self.emit_tx_cond_expr(mod_id, slice_type, record_rewrites, cursors, cond),
                self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    then_expr,
                    expected
                ),
                self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    else_expr,
                    expected
                )
            ),
            UiExpr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                // `const enum` compile-time member folding!
                if let UiExpr::Ident(ename, _) = object.peel_parens()
                    && let Some(cv) = self.prog.lookup_const_enum_member(mod_id, ename, prop)
                {
                    return match cv {
                        crate::engine::compiler::ui::ast::ConstEnumValue::Int(i) => i.to_string(),
                        crate::engine::compiler::ui::ast::ConstEnumValue::Float(f) => f.to_string(),
                        crate::engine::compiler::ui::ast::ConstEnumValue::Str(s) => quote_js_str(s),
                    };
                }
                if let Some(sym) = self.prog.resolve_member_symbol(mod_id, expr) {
                    match sym {
                        ResolvedSymbol::Buffer(bid) => {
                            return self.prog.buffers[bid].mangled_name.clone();
                        }
                        ResolvedSymbol::Const(cid) => {
                            return self.prog.consts[cid].mangled_name.clone();
                        }
                        ResolvedSymbol::Helper(hid) => {
                            return self.prog.helpers[hid].mangled_name.clone();
                        }
                        _ => {}
                    }
                }
                let obj_s = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    object,
                    None,
                );
                let dot = if *optional { "?." } else { "." };
                format!("{obj_s}{dot}{prop}")
            }
            UiExpr::Index {
                object,
                index,
                optional,
                ..
            } => {
                let obj_s = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    object,
                    None,
                );
                let idx_s = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    index,
                    None,
                );
                if *optional {
                    format!("{obj_s}?.[{idx_s}]")
                } else {
                    format!("{obj_s}[{idx_s}]")
                }
            }
            UiExpr::Array(elems, _) => {
                let elem_exp = match expected {
                    Some(ModelType::Array(e)) => Some(e.as_ref()),
                    _ => None,
                };
                let items: Vec<String> = elems
                    .iter()
                    .map(|el| match el {
                        UiArrayElem::Expr(e) => self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            e,
                            elem_exp,
                        ),
                        UiArrayElem::Spread(e, _) => format!(
                            "...{}",
                            self.emit_tx_value_expr(
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                e,
                                None
                            )
                        ),
                        UiArrayElem::Hole => String::new(),
                    })
                    .collect();
                format!("[{}]", items.join(", "))
            }
            UiExpr::Object(props, _) => {
                // Reorder object literal keys to match `PackedStruct` interface declaration order!
                let layout = self.layout;
                let mut evaluate = |p_val: &UiExpr, f_exp: Option<&ModelType>| {
                    self.emit_tx_value_expr(
                        mod_id,
                        slice_type,
                        record_rewrites,
                        cursors,
                        p_val,
                        f_exp,
                    )
                };
                emit_reordered_object_literal(layout, props, expected, &mut evaluate)
            }
            UiExpr::Call {
                callee,
                type_args,
                args,
                optional,
                ..
            } => {
                // Intrinsics: `encode(x)`, `decode<T>(s)`, `clone(x)`, `nextRandom(d)`!
                if let Some(ResolvedSymbol::Intrinsic(intr)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    match intr {
                        IntrinsicKind::Encode => {
                            if let Some(UiCallArg::Expr(a0)) = args.first() {
                                let arg_mty = self.infer_tx_expr_model_type(
                                    mod_id,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    a0,
                                );
                                // Wrap `_d` reads in a pure borrowing helper so `TREE_PARAM0` stays intact on `7b656d4a`!
                                if let Some(mty) = arg_mty {
                                    if let Some(DraftLValue::StructField(ch)) = self
                                        .resolve_draft_lvalue(
                                            mod_id,
                                            slice_type,
                                            record_rewrites,
                                            cursors,
                                            a0,
                                        )
                                        && matches!(slice_type, ModelType::Struct(_))
                                    {
                                        let uid = self.fresh_uid();
                                        let hname = format!("__pui_txenc_{uid}");
                                        let slice_ts = slice_type.ts_type_str(&self.layout.structs);
                                        let acc = format_chain_access("_s", &ch);
                                        let enc_call =
                                            inline_encode_expr(&acc, &mty, &self.layout.structs);
                                        self.helper_defs.push_str(&format!(
                                            "function {hname}(_s: {slice_ts}): string {{\n  return {enc_call};\n}}\n"
                                        ));
                                        return format!("{hname}(_d)");
                                    }
                                    let a_s = self.emit_tx_value_expr(
                                        mod_id,
                                        slice_type,
                                        record_rewrites,
                                        cursors,
                                        a0,
                                        Some(&mty),
                                    );
                                    return inline_encode_expr(&a_s, &mty, &self.layout.structs);
                                }
                            }
                        }
                        IntrinsicKind::Decode => {
                            if let Some(UiCallArg::Expr(a0)) = args.first() {
                                let a_s = self.emit_tx_value_expr(
                                    mod_id,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    a0,
                                    None,
                                );
                                let target_mty = expected.cloned().or_else(|| {
                                    type_args.first().and_then(|ta| {
                                        resolve_ui_type_against_layout(
                                            self.prog,
                                            self.layout,
                                            mod_id,
                                            ta,
                                        )
                                    })
                                });
                                if let Some(mty) = target_mty {
                                    return format!(
                                        "__pui_dec_{}({a_s})",
                                        mty.codec_slug(&self.layout.structs)
                                    );
                                }
                                return format!("JSON.parse({a_s})");
                            }
                        }
                        IntrinsicKind::Clone => {
                            if let Some(UiCallArg::Expr(a0)) = args.first() {
                                let arg_mty = self
                                    .infer_tx_expr_model_type(
                                        mod_id,
                                        slice_type,
                                        record_rewrites,
                                        cursors,
                                        a0,
                                    )
                                    .or_else(|| expected.cloned());
                                let a_s = self.emit_tx_value_expr(
                                    mod_id,
                                    slice_type,
                                    record_rewrites,
                                    cursors,
                                    a0,
                                    arg_mty.as_ref(),
                                );
                                if let Some(mty) = arg_mty {
                                    return inline_clone_expr(&a_s, &mty, &self.layout.structs);
                                }
                                return a_s;
                            }
                        }
                        IntrinsicKind::NextRandom => {
                            return "((_d.seed = ((_d.seed * 1664525 + 1013904223) >>> 0)) / 4294967296)"
                                .to_owned();
                        }
                        _ => {}
                    }
                }

                let callee_s = self.emit_tx_value_expr(
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    callee,
                    None,
                );
                let args_s: Vec<String> = args
                    .iter()
                    .map(|a| match a {
                        UiCallArg::Expr(e) => self.emit_tx_value_expr(
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            e,
                            None,
                        ),
                        UiCallArg::Spread(e, _) => format!(
                            "...{}",
                            self.emit_tx_value_expr(
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                e,
                                None
                            )
                        ),
                    })
                    .collect();
                let op_call = if *optional { "?.(" } else { "(" };
                format!("{callee_s}{op_call}{})", args_s.join(", "))
            }
            _ => emit_general_expr(
                self.prog,
                self.layout,
                mod_id,
                expr,
                expected,
                &BTreeMap::new(),
            ),
        }
    }

    fn infer_tx_expr_model_type(
        &mut self,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
    ) -> Option<ModelType> {
        match self.resolve_draft_lvalue(mod_id, slice_type, record_rewrites, cursors, expr)? {
            DraftLValue::StructField(ch) => self.layout.resolve_field_chain(slice_type, &ch),
            DraftLValue::ArrayElem {
                arr_chain,
                elem_sub,
                ..
            } => {
                let ModelType::Array(elem) =
                    self.layout.resolve_field_chain(slice_type, &arr_chain)?
                else {
                    return None;
                };
                self.layout.resolve_field_chain(&elem, &elem_sub)
            }
        }
    }

    // ---- Dense `__pui_step(model: Model): Model` & Request Delivery Router ----

    #[allow(clippy::too_many_lines)]
    fn emit_step_and_deliver(&mut self) -> String {
        let mut out = String::new();
        let Some(root_ty) = self.layout.root_type.clone() else {
            out.push_str("function __pui_step(m: any): any { return m; }\n");
            out.push_str("function __pui_deliver_cb(_cb: number, _lens: number, _rkn: number, _rks: string, _rh: number, _ok: boolean, _val: any): void {}\n");
            return out;
        };
        let root_ts = root_ty.ts_type_str(&self.layout.structs);

        // 1. Emit pure-borrowing row finder helpers `__pui_find_row_<lensId>(m: Model, rkn: number, rks: string, rh: number): number`
        // for every `LensKind::ArrayRow`!
        let lenses_snapshot = self.lenses.clone();
        for lens in &lenses_snapshot {
            if let LensKind::ArrayRow {
                array_path,
                key_field,
                ..
            } = &lens.kind
            {
                let lid = lens.lens_id;
                let arr_acc = format_chain_access("m", array_path);
                let fname = format!("__pui_find_row_{lid}");
                out.push_str(&format!(
                    "function {fname}(m: {root_ts}, rkn: number, rks: string, rh: number): number {{\n  const arr = {arr_acc};\n  const n = arr.length;\n"
                ));
                match key_field {
                    Some((kname, false)) => {
                        out.push_str(&format!(
                            "  if (rh >= 0 && rh < n && arr[rh].{kname} === rkn) return rh;\n  for (let i = 0; i < n; i++) if (arr[i].{kname} === rkn) return i;\n  __pui_dropped_row_msgs++;\n  return -1;\n"
                        ));
                    }
                    Some((kname, true)) => {
                        out.push_str(&format!(
                            "  if (rh >= 0 && rh < n && arr[rh].{kname} === rks) return rh;\n  for (let i = 0; i < n; i++) if (arr[i].{kname} === rks) return i;\n  __pui_dropped_row_msgs++;\n  return -1;\n"
                        ));
                    }
                    None => {
                        out.push_str(
                            "  if (rh >= 0 && rh < n) return rh;\n  __pui_dropped_row_msgs++;\n  return -1;\n",
                        );
                    }
                }
                out.push_str("}\n");
            }
        }

        // 2. Emit `__pui_step(m: Model): Model`!
        // Remember: Drain ONLY the messages that were in the queue when `step` started (`implementation.md` 6.2 Drain policy)!
        let mut step_wrappers = String::new();
        let mut step_out = String::new();
        step_out.push_str(&format!(
            "function __pui_step(m: {root_ts}): {root_ts} {{\n"
        ));
        if self.tx_infos.is_empty() {
            step_out.push_str("  __pui_q_clear();\n  return { ...m };\n}\n");
        } else {
            step_out.push_str(
                "  const __end = __pui_q_count;\n  for (let __qi = 0; __qi < __end; __qi++) {\n    const __slot = (__pui_q_head + __qi) & __PUI_Q_MASK;\n    const __tx = __PUI_Q_TX[__slot];\n    const __lens = __PUI_Q_LENS[__slot];\n    const __rkn = __PUI_Q_RKN[__slot];\n    const __rks = __PUI_Q_RKS[__slot];\n    const __rh = __PUI_Q_HINT[__slot];\n    const __nb = __PUI_Q_NBASE[__slot];\n    const __sb = __PUI_Q_SBASE[__slot];\n    __pui_cur_tx = __tx; __pui_cur_lens = __lens; __pui_cur_rk_num = __rkn; __pui_cur_rk_str = __rks; __pui_cur_hint = __rh;\n",
            );

            let tx_infos_snapshot = self.tx_infos.clone();
            for (ti_idx, tinfo) in tx_infos_snapshot.iter().enumerate() {
                let tid = tinfo.tx_id as usize;
                let cond_kw = if ti_idx == 0 { "if" } else { "else if" };
                step_out.push_str(&format!("    {cond_kw} (__tx === {}) {{\n", tinfo.tx_id));

                // Unpack queue arguments for `tinfo`
                let mut num_off = 0usize;
                let mut str_off = 0usize;
                let mut call_reg_args = Vec::new();
                for (pi, fp) in tinfo.flat_params.iter().enumerate() {
                    let arg_var = format!("__qa_{tid}_{pi}");
                    if fp.is_string {
                        if fp.ts_type.contains("null") {
                            let null_flag_off = num_off;
                            num_off += 1;
                            step_out.push_str(&format!(
                                "      const {arg_var}: string | null = __PUI_Q_NUMS[__nb + {null_flag_off}] === 0 ? null : __PUI_Q_STRS[__sb + {str_off}];\n"
                            ));
                        } else {
                            step_out.push_str(&format!(
                                "      const {arg_var}: string = __PUI_Q_STRS[__sb + {str_off}];\n"
                            ));
                        }
                        str_off += 1;
                    } else if fp.ts_type == "boolean" {
                        step_out.push_str(&format!(
                            "      const {arg_var}: boolean = __PUI_Q_NUMS[__nb + {num_off}] !== 0;\n"
                        ));
                        num_off += 1;
                    } else {
                        step_out.push_str(&format!(
                            "      const {arg_var}: number = __PUI_Q_NUMS[__nb + {num_off}];\n"
                        ));
                        num_off += 1;
                    }
                    if pi < 7 {
                        call_reg_args.push(arg_var);
                    } else {
                        let ov = pi - 7;
                        if fp.is_string {
                            step_out.push_str(&format!(
                                "      __PUI_TX_OSTR[{ov}] = {arg_var} === null ? \"\" : {arg_var};\n"
                            ));
                        } else {
                            step_out
                                .push_str(&format!("      __PUI_TX_ONUM[{ov}] = +({arg_var});\n"));
                        }
                    }
                }
                let reg_tail: String = call_reg_args.iter().map(|a| format!(", {a}")).collect();

                // Match lenses whose `target_type == tinfo.slice_type`!
                let matching_lenses: Vec<CompiledLens> = lenses_snapshot
                    .iter()
                    .filter(|l| l.target_type == tinfo.slice_type)
                    .cloned()
                    .collect();

                let dom_id = self.summaries.txs[tid].domain_id;
                let unc_mask = &self.dirty.tx_unconditional_masks[tid];

                for (li, ml) in matching_lenses.iter().enumerate() {
                    let lkw = if li == 0 { "if" } else { "else if" };
                    match &ml.kind {
                        LensKind::Root => {
                            step_out
                                .push_str(&format!("      {lkw} (__lens === {}) {{\n", ml.lens_id));
                            emit_set_dirty_words(&mut step_out, 0, unc_mask, 8);
                            for (edom, emask) in &self.dirty.tx_elem_domain_masks[tid] {
                                emit_set_dirty_words(&mut step_out, *edom, emask, 8);
                            }
                            step_out.push_str(&format!(
                                "        m = {}(m{reg_tail});\n      }}\n",
                                tinfo.fn_name
                            ));
                        }
                        LensKind::StructPath(chain) => {
                            step_out
                                .push_str(&format!("      {lkw} (__lens === {}) {{\n", ml.lens_id));
                            // Map slice writes prefixed by `chain` into root domain dirty bits!
                            let mut root_paths = BTreeSet::new();
                            for wp in self.summaries.txs[tid].all_writes() {
                                let mut pfx = chain.clone();
                                if let ModelPath::Field(f) = wp {
                                    pfx.extend(f);
                                    root_paths.insert(ModelPath::Field(pfx));
                                }
                            }
                            let rmask = self.dirty.domains[0].write_mask_for(&root_paths);
                            emit_set_dirty_words(&mut step_out, 0, &rmask, 8);
                            let sub_acc = format_chain_access("m", chain);
                            let mut dummy = BTreeSet::new();
                            let spread = self.build_merged_spread_expr(
                                "m",
                                &root_ty,
                                &[(
                                    chain.clone(),
                                    format!("{}({sub_acc}{reg_tail})", tinfo.fn_name),
                                )],
                                &mut dummy,
                            );
                            step_out.push_str(&format!("        m = {spread};\n      }}\n"));
                        }
                        LensKind::ArrayRow {
                            array_path,
                            dirty_list_slot,
                            ..
                        } => {
                            step_out.push_str(&format!(
                                "      {lkw} (__lens === {}) {{\n        const __ri = __pui_find_row_{}(m, __rkn, __rks, __rh);\n        if (__ri >= 0) {{\n",
                                ml.lens_id, ml.lens_id
                            ));
                            // Set root `ArrayElements(array_path)` dirty bit + dirty-row index + element-domain mask!
                            let root_elem_mask = self.dirty.domains[0].write_mask_for(
                                std::iter::once(&ModelPath::ArrayElements(array_path.clone())),
                            );
                            emit_set_dirty_words(&mut step_out, 0, &root_elem_mask, 10);
                            emit_set_dirty_words(
                                &mut step_out,
                                dom_id,
                                &self.dirty.tx_all_masks[tid],
                                10,
                            );
                            let elem_w0 = self.dirty.tx_all_masks[tid].words[0];
                            step_out.push_str(&format!(
                                "          __pui_markDirtyRow({dirty_list_slot}, __ri, {elem_w0});\n"
                            ));
                            let mut dummy = BTreeSet::new();
                            let spread = if array_path.len() >= 2 && call_reg_args.len() <= 6 {
                                let depth = array_path.len() - 1;
                                let parent_chain = array_path[..depth].to_vec();
                                let arr_field = &array_path[depth];
                                let parent_ty = self
                                    .layout
                                    .resolve_field_chain(&root_ty, &parent_chain)
                                    .unwrap_or_else(|| root_ty.clone());
                                let parent_ts = parent_ty.ts_type_str(&self.layout.structs);
                                let wuid = self.fresh_uid();
                                let wname = format!("__pui_step_rowwrap_{wuid}");
                                let w_params: String = call_reg_args
                                    .iter()
                                    .enumerate()
                                    .map(|(k, _)| {
                                        let pt = tinfo.flat_params[k].ts_type;
                                        format!(", __a{k}: {pt}")
                                    })
                                    .collect();
                                let w_fwd: String = (0..call_reg_args.len())
                                    .map(|k| format!(", __a{k}"))
                                    .collect();
                                let inner_spread = self.build_single_field_override_spread(
                                    "_p",
                                    &parent_ty,
                                    arr_field,
                                    &format!(
                                        "_p.{arr_field}.with(__ri, {}(_p.{arr_field}[__ri]{w_fwd}))",
                                        tinfo.fn_name
                                    ),
                                );
                                step_wrappers.push_str(&format!(
                                    "function {wname}(_p: {parent_ts}, __ri: number{w_params}): {parent_ts} {{\n  return {inner_spread};\n}}\n"
                                ));
                                if parent_ty.is_non_scalar_heap() {
                                    self.ownership_obligations
                                        .push((wname.clone(), 0, Span::default(), true));
                                }
                                let parent_acc = format_chain_access("m", &parent_chain);
                                self.build_merged_spread_expr(
                                    "m",
                                    &root_ty,
                                    &[(
                                        parent_chain,
                                        format!("{wname}({parent_acc}, __ri{reg_tail})"),
                                    )],
                                    &mut dummy,
                                )
                            } else {
                                let arr_acc = format_chain_access("m", array_path);
                                let with_expr = format!(
                                    "{arr_acc}.with(__ri, {}({arr_acc}[__ri]{reg_tail}))",
                                    tinfo.fn_name
                                );
                                self.build_merged_spread_expr(
                                    "m",
                                    &root_ty,
                                    &[(array_path.clone(), with_expr)],
                                    &mut dummy,
                                )
                            };
                            step_out.push_str(&format!(
                                "          m = {spread};\n        }}\n      }}\n"
                            ));
                        }
                    }
                }
                let _ = dom_id;
                step_out.push_str("    }\n");
            }
            step_out.push_str("  }\n  __pui_q_pop_n(__end);\n  return m;\n}\n");
        }
        out.push_str(&step_wrappers);
        out.push_str(&step_out);

        if root_ty.is_non_scalar_heap() {
            let sp = self
                .prog
                .app
                .as_ref()
                .map_or_else(Span::default, |a| a.span);
            self.ownership_obligations.push((
                "__pui_step".to_owned(),
                self.prog.entry_module,
                sp,
                true,
            ));
        }

        // 3. Emit `__pui_deliver_cb(...)` for `app.deliver(requestId, ok, value)`!
        out.push_str(
            "function __pui_deliver_cb(cbId: number, lens: number, rkn: number, rks: string, rh: number, ok: boolean, val: any): void {\n",
        );
        for cb in &self.request_callbacks {
            let tx_id = self.prog.txs[cb.target_tx_id].tx_id;
            out.push_str(&format!("  if (cbId === {}) {{\n", cb.cb_id));
            if let Some(ref fields) = cb.result_record_fields {
                let mut nums = Vec::new();
                let mut strs = Vec::new();
                for (fname, fkind) in fields {
                    let fval = if fname == "ok" {
                        "ok".to_owned()
                    } else if fname == "error" {
                        "(ok ? \"\" : (\"\" + val))".to_owned()
                    } else if fname == "value" {
                        "(ok ? val : null)".to_owned()
                    } else if let Some(sf) = fname.strip_prefix("value.") {
                        format!("(ok && val != null ? val.{sf} : null)")
                    } else {
                        format!("(val != null ? val.{fname} : null)")
                    };
                    match fkind {
                        FlatScalarKind::Boolean => nums.push(format!("(({fval}) ? 1 : 0)")),
                        FlatScalarKind::Number | FlatScalarKind::NullableNumber => {
                            nums.push(format!("(({fval}) == null ? 0 : +({fval}))"));
                        }
                        FlatScalarKind::String => {
                            strs.push(format!("(({fval}) == null ? \"\" : (\"\" + ({fval})))"));
                        }
                        FlatScalarKind::NullableString => {
                            nums.push(format!("(({fval}) == null ? 0 : 1)"));
                            strs.push(format!("(({fval}) == null ? \"\" : (\"\" + ({fval})))"));
                        }
                    }
                }
                out.push_str(&format!(
                    "    __pui_q_push({tx_id}, lens, rkn, rks, rh, [{}], [{}]);\n",
                    nums.join(", "),
                    strs.join(", ")
                ));
            } else {
                out.push_str(&format!(
                    "    if (typeof val === \"string\") __pui_q_push({tx_id}, lens, rkn, rks, rh, [], [val]); else __pui_q_push({tx_id}, lens, rkn, rks, rh, [+val], []);\n"
                ));
            }
            out.push_str("    return;\n  }\n");
        }
        out.push_str("}\n");

        out
    }

    fn expr_contains_next_random(&self, mod_id: ModuleId, expr: &UiExpr) -> bool {
        match expr.peel_parens() {
            UiExpr::Call { callee, args, .. } => {
                if matches!(
                    self.prog.resolve_member_symbol(mod_id, callee),
                    Some(ResolvedSymbol::Intrinsic(IntrinsicKind::NextRandom))
                ) {
                    return true;
                }
                self.expr_contains_next_random(mod_id, callee)
                    || args.iter().any(|a| match a {
                        UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => {
                            self.expr_contains_next_random(mod_id, e)
                        }
                    })
            }
            UiExpr::Unary { expr: inner, .. }
            | UiExpr::NonNull(inner, _)
            | UiExpr::TypeAs { expr: inner, .. }
            | UiExpr::Member { object: inner, .. } => {
                self.expr_contains_next_random(mod_id, inner)
            }
            UiExpr::Binary { left, right, .. }
            | UiExpr::Index {
                object: left,
                index: right,
                ..
            }
            | UiExpr::Assign {
                target: left,
                value: right,
                ..
            } => {
                self.expr_contains_next_random(mod_id, left)
                    || self.expr_contains_next_random(mod_id, right)
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.expr_contains_next_random(mod_id, cond)
                    || self.expr_contains_next_random(mod_id, then_expr)
                    || self.expr_contains_next_random(mod_id, else_expr)
            }
            UiExpr::Template { parts, .. } => parts
                .iter()
                .any(|(e, _)| self.expr_contains_next_random(mod_id, e)),
            UiExpr::Array(elems, _) => elems.iter().any(|el| match el {
                UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) => {
                    self.expr_contains_next_random(mod_id, e)
                }
                UiArrayElem::Hole => false,
            }),
            UiExpr::Object(props, _) => props.iter().any(|p| match p {
                UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } => {
                    self.expr_contains_next_random(mod_id, value)
                }
                UiObjProp::Method { .. } => false,
            }),
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn hoist_next_random_in_expr(
        &mut self,
        tid: usize,
        mod_id: ModuleId,
        slice_type: &ModelType,
        record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
        cursors: &BTreeMap<String, CursorTarget>,
        expr: &UiExpr,
        out: &mut String,
        indent: usize,
        saw_model_reuse: &mut bool,
        shapes_emitted: &mut BTreeSet<String>,
    ) -> UiExpr {
        let pad = " ".repeat(indent);
        match expr {
            UiExpr::Paren(inner, sp) => UiExpr::Paren(
                Box::new(self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    inner,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                )),
                *sp,
            ),
            UiExpr::NonNull(inner, sp) => UiExpr::NonNull(
                Box::new(self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    inner,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                )),
                *sp,
            ),
            UiExpr::TypeAs {
                expr: inner,
                ty,
                is_const,
                span,
            } => UiExpr::TypeAs {
                expr: Box::new(self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    inner,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                )),
                ty: ty.clone(),
                is_const: *is_const,
                span: *span,
            },
            UiExpr::Unary {
                op,
                expr: inner,
                span,
            } => UiExpr::Unary {
                op: *op,
                expr: Box::new(self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    inner,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                )),
                span: *span,
            },
            UiExpr::Binary {
                op,
                left,
                right,
                span,
            } => {
                let l = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    left,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                let r = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    right,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                UiExpr::Binary {
                    op: *op,
                    left: Box::new(l),
                    right: Box::new(r),
                    span: *span,
                }
            }
            UiExpr::Assign {
                op,
                target,
                value,
                span,
            } => {
                let v = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    value,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                UiExpr::Assign {
                    op: *op,
                    target: target.clone(),
                    value: Box::new(v),
                    span: *span,
                }
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                span,
            } => {
                let c = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    cond,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                let t = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    then_expr,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                let e = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    else_expr,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                UiExpr::Cond {
                    cond: Box::new(c),
                    then_expr: Box::new(t),
                    else_expr: Box::new(e),
                    span: *span,
                }
            }
            UiExpr::Call {
                callee,
                type_args,
                args,
                optional,
                span,
            } => {
                if matches!(
                    self.prog.resolve_member_symbol(mod_id, callee),
                    Some(ResolvedSymbol::Intrinsic(IntrinsicKind::NextRandom))
                ) {
                    let mut seed_chain = args
                        .first()
                        .and_then(|a| match a {
                            UiCallArg::Expr(a0) => self.resolve_draft_lvalue(
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                a0,
                            ),
                            UiCallArg::Spread(_, _) => None,
                        })
                        .and_then(|lv| match lv {
                            DraftLValue::StructField(ch) => Some(ch),
                            DraftLValue::ArrayElem { .. } => None,
                        })
                        .unwrap_or_default();
                    seed_chain.push("seed".to_owned());
                    let uid = self.fresh_uid();
                    let nrv = format!("__nr_{uid}");
                    let val_v = format!("__nrv_{uid}");
                    let seed_acc = format_chain_access("_d", &seed_chain);
                    out.push_str(&format!(
                        "{pad}const {nrv} = (({seed_acc} * 1664525 + 1013904223) >>> 0);\n"
                    ));
                    self.emit_root_write_dirty(
                        tid,
                        &[ModelPath::Field(seed_chain.clone())],
                        out,
                        indent,
                    );
                    let spread = self.build_merged_spread_expr(
                        "_d",
                        slice_type,
                        &[(seed_chain, nrv.clone())],
                        shapes_emitted,
                    );
                    out.push_str(&format!(
                        "{pad}_d = {spread};\n{pad}const {val_v} = ({nrv} / 4294967296);\n"
                    ));
                    *saw_model_reuse = true;
                    return UiExpr::Ident(val_v, *span);
                }
                let new_callee = self.hoist_next_random_in_expr(
                    tid,
                    mod_id,
                    slice_type,
                    record_rewrites,
                    cursors,
                    callee,
                    out,
                    indent,
                    saw_model_reuse,
                    shapes_emitted,
                );
                let new_args = args
                    .iter()
                    .map(|a| match a {
                        UiCallArg::Expr(ae) => UiCallArg::Expr(self.hoist_next_random_in_expr(
                            tid,
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            ae,
                            out,
                            indent,
                            saw_model_reuse,
                            shapes_emitted,
                        )),
                        UiCallArg::Spread(ae, sp) => UiCallArg::Spread(
                            self.hoist_next_random_in_expr(
                                tid,
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                ae,
                                out,
                                indent,
                                saw_model_reuse,
                                shapes_emitted,
                            ),
                            *sp,
                        ),
                    })
                    .collect();
                UiExpr::Call {
                    callee: Box::new(new_callee),
                    type_args: type_args.clone(),
                    args: new_args,
                    optional: *optional,
                    span: *span,
                }
            }
            UiExpr::Template { head, parts, span } => UiExpr::Template {
                head: head.clone(),
                parts: parts
                    .iter()
                    .map(|(pe, tail)| {
                        (
                            self.hoist_next_random_in_expr(
                                tid,
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                pe,
                                out,
                                indent,
                                saw_model_reuse,
                                shapes_emitted,
                            ),
                            tail.clone(),
                        )
                    })
                    .collect(),
                span: *span,
            },
            UiExpr::Array(elems, span) => UiExpr::Array(
                elems
                    .iter()
                    .map(|el| match el {
                        UiArrayElem::Expr(e) => UiArrayElem::Expr(self.hoist_next_random_in_expr(
                            tid,
                            mod_id,
                            slice_type,
                            record_rewrites,
                            cursors,
                            e,
                            out,
                            indent,
                            saw_model_reuse,
                            shapes_emitted,
                        )),
                        UiArrayElem::Spread(e, sp) => UiArrayElem::Spread(
                            self.hoist_next_random_in_expr(
                                tid,
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                e,
                                out,
                                indent,
                                saw_model_reuse,
                                shapes_emitted,
                            ),
                            *sp,
                        ),
                        UiArrayElem::Hole => UiArrayElem::Hole,
                    })
                    .collect(),
                *span,
            ),
            UiExpr::Object(props, span) => UiExpr::Object(
                props
                    .iter()
                    .map(|p| match p {
                        UiObjProp::KeyVal {
                            key,
                            key_span,
                            value,
                            shorthand,
                            span: psp,
                        } => UiObjProp::KeyVal {
                            key: key.clone(),
                            key_span: *key_span,
                            value: self.hoist_next_random_in_expr(
                                tid,
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                value,
                                out,
                                indent,
                                saw_model_reuse,
                                shapes_emitted,
                            ),
                            shorthand: *shorthand,
                            span: *psp,
                        },
                        UiObjProp::Spread {
                            expr: se,
                            span: psp,
                        } => UiObjProp::Spread {
                            expr: self.hoist_next_random_in_expr(
                                tid,
                                mod_id,
                                slice_type,
                                record_rewrites,
                                cursors,
                                se,
                                out,
                                indent,
                                saw_model_reuse,
                                shapes_emitted,
                            ),
                            span: *psp,
                        },
                        other => other.clone(),
                    })
                    .collect(),
                *span,
            ),
            other => other.clone(),
        }
    }
}

#[derive(Clone, Debug)]
enum CursorTarget {
    Struct(Vec<String>),
    ArrayElem {
        arr_chain: Vec<String>,
        idx_var: String,
    },
}

#[derive(Clone, Debug)]
enum DraftLValue {
    StructField(Vec<String>),
    ArrayElem {
        arr_chain: Vec<String>,
        idx_ts: String,
        elem_sub: Vec<String>,
    },
}

fn stmt_as_slice(stmt: &UiStmt) -> &[UiStmt] {
    match stmt {
        UiStmt::Block(b, _) => b.as_slice(),
        other => std::slice::from_ref(other),
    }
}

fn format_chain_access(root: &str, chain: &[String]) -> String {
    if chain.is_empty() {
        root.to_owned()
    } else {
        format!("{root}.{}", chain.join("."))
    }
}

fn format_tx_param_sig(slice_ts: &str, flat_params: &[FlattenedQueueParam]) -> String {
    let mut parts = vec![format!("_d: {slice_ts}")];
    for fp in flat_params.iter().take(7) {
        parts.push(format!("{}: {}", fp.param_name, fp.ts_type));
    }
    parts.join(", ")
}

fn format_tx_forward_args(flat_params: &[FlattenedQueueParam]) -> String {
    let mut parts = vec!["_d".to_owned()];
    for fp in flat_params.iter().take(7) {
        parts.push(fp.param_name.clone());
    }
    parts.join(", ")
}

pub fn emit_set_dirty_words(out: &mut String, dom_id: usize, mask: &DirtyMask, indent: usize) {
    let pad = " ".repeat(indent);
    for (w, &bits) in mask.words.iter().enumerate() {
        if bits != 0 {
            if dom_id == 0 {
                out.push_str(&format!(
                    "{pad}__PUI_DIRTY[{w}] = __PUI_DIRTY[{w}] | {bits};\n"
                ));
            } else {
                out.push_str(&format!(
                    "{pad}__PUI_EDOM_DIRTY[{dom_id}] = __PUI_EDOM_DIRTY[{dom_id}] | {bits};\n"
                ));
            }
        }
    }
}

fn find_struct_field_paths(
    structs: &[crate::engine::compiler::ui::model::ModelStruct],
    cur_sid: ModelStructId,
    target_sid: ModelStructId,
    prefix: &mut Vec<String>,
    out: &mut Vec<Vec<String>>,
) {
    if prefix.len() > 6 {
        return;
    }
    for f in &structs[cur_sid].fields {
        prefix.push(f.name.clone());
        if f.ty == ModelType::Struct(target_sid) {
            out.push(prefix.clone());
        } else if let ModelType::Struct(csid) = f.ty {
            find_struct_field_paths(structs, csid, target_sid, prefix, out);
        }
        prefix.pop();
    }
}

#[must_use]
pub fn sanitize_ident(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[must_use]
pub fn quote_js_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    crate::engine::compiler::ui::diag::push_json_escaped(&mut out, s);
    out.push('"');
    out
}

pub fn push_tpl_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '`' => out.push_str("\\`"),
            '\\' => out.push_str("\\\\"),
            '$' => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
}

/// Emit an object literal with its property keys reordered to match its `PackedStruct`
/// `interface` declaration order (`docs/perceus-ui/design.md` C5)!
pub fn emit_reordered_object_literal(
    layout: &ModelLayout,
    props: &[UiObjProp],
    expected: Option<&ModelType>,
    emit_val: &mut dyn FnMut(&UiExpr, Option<&ModelType>) -> String,
) -> String {
    let has_spread_or_method = props.iter().any(|p| !matches!(p, UiObjProp::KeyVal { .. }));
    if !has_spread_or_method && let Some(sid) = layout.match_literal_struct(props, expected) {
        let st = &layout.structs[sid];
        let mut ordered = Vec::with_capacity(st.fields.len());
        let mut all_found = props.len() == st.fields.len();
        if all_found {
            for sf in &st.fields {
                if let Some(UiObjProp::KeyVal { value, .. }) = props
                    .iter()
                    .find(|p| matches!(p, UiObjProp::KeyVal { key, .. } if key == &sf.name))
                {
                    let val_s = emit_val(value, Some(&sf.ty));
                    ordered.push(format!("{}: {val_s}", sf.name));
                } else {
                    all_found = false;
                    break;
                }
            }
            if all_found {
                return format!("{{ {} }}", ordered.join(", "));
            }
        }
    }

    let items: Vec<String> = props
        .iter()
        .map(|p| match p {
            UiObjProp::KeyVal { key, value, .. } => {
                let f_exp = expected.and_then(|e| layout.resolve_single_field(e, key));
                let vs = emit_val(value, f_exp.as_ref());
                if is_valid_js_ident(key) {
                    format!("{key}: {vs}")
                } else {
                    format!("{}: {vs}", quote_js_str(key))
                }
            }
            UiObjProp::Spread { expr, .. } => format!("...{}", emit_val(expr, None)),
            UiObjProp::Method { name, .. } => format!("{name}() {{}}"),
        })
        .collect();
    format!("{{ {} }}", items.join(", "))
}

fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

pub fn resolve_ui_type_against_layout(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    ty: &crate::engine::compiler::ui::ast::UiType,
) -> Option<ModelType> {
    match ty {
        crate::engine::compiler::ui::ast::UiType::Number(_) => Some(ModelType::Number),
        crate::engine::compiler::ui::ast::UiType::Boolean(_) => Some(ModelType::Boolean),
        crate::engine::compiler::ui::ast::UiType::String(_) => Some(ModelType::String),
        crate::engine::compiler::ui::ast::UiType::Array(inner, _) => {
            resolve_ui_type_against_layout(prog, layout, mod_id, inner)
                .map(|t| ModelType::Array(Box::new(t)))
        }
        crate::engine::compiler::ui::ast::UiType::Ref { name, .. } => {
            if let Some(crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                iid,
            )) = prog.resolve_type(mod_id, name)
            {
                let iname = &prog.interfaces[iid].local_name;
                return layout
                    .structs
                    .iter()
                    .find(|s| s.original_name == *iname)
                    .map(|s| ModelType::Struct(s.id));
            }
            None
        }
        _ => None,
    }
}

/// General TypeScript statement emitter (with `PackedStruct` literal reordering & cross-module symbol mangling)
/// used for `init()`, pure helpers, `onError`, and `migrate`.
pub fn emit_general_stmt(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    stmt: &UiStmt,
    expected_ret: Option<&ModelType>,
    renames: &BTreeMap<String, String>,
    indent: usize,
) -> String {
    let pad = " ".repeat(indent);
    match stmt {
        UiStmt::Empty(_) => String::new(),
        UiStmt::Block(bs, _) => {
            let mut s = format!("{pad}{{\n");
            for b in bs {
                s.push_str(&emit_general_stmt(
                    prog,
                    layout,
                    mod_id,
                    b,
                    expected_ret,
                    renames,
                    indent + 2,
                ));
            }
            s.push_str(&format!("{pad}}}\n"));
            s
        }
        UiStmt::Var { kind, decls, .. } => {
            let kw = if *kind == crate::engine::compiler::ui::ast::VarDeclKind::Const {
                "const"
            } else {
                "let"
            };
            let mut out = String::new();
            for d in decls {
                if let UiBindingPattern::Ident(vname, _) = &d.pattern {
                    let exp =
                        d.ty.as_ref()
                            .and_then(|t| resolve_ui_type_against_layout(prog, layout, mod_id, t));
                    match &d.init {
                        Some(init) => {
                            let rhs = emit_general_expr(
                                prog,
                                layout,
                                mod_id,
                                init,
                                exp.as_ref(),
                                renames,
                            );
                            if let Some(ref mty) = exp {
                                out.push_str(&format!(
                                    "{pad}{kw} {vname}: {} = {rhs};\n",
                                    mty.ts_type_str(&layout.structs)
                                ));
                            } else {
                                out.push_str(&format!("{pad}{kw} {vname} = {rhs};\n"));
                            }
                        }
                        None => out.push_str(&format!("{pad}{kw} {vname};\n")),
                    }
                }
            }
            out
        }
        UiStmt::Return(None, _) => format!("{pad}return;\n"),
        UiStmt::Return(Some(e), _) => {
            let es = emit_general_expr(prog, layout, mod_id, e, expected_ret, renames);
            format!("{pad}return {es};\n")
        }
        UiStmt::Expr(e, _) => {
            let es = emit_general_expr(prog, layout, mod_id, e, None, renames);
            format!("{pad}{es};\n")
        }
        UiStmt::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            let cs = emit_general_expr(prog, layout, mod_id, cond, None, renames);
            let tb = emit_general_stmt(
                prog,
                layout,
                mod_id,
                then_branch,
                expected_ret,
                renames,
                indent + 2,
            );
            let mut s = format!("{pad}if ({cs}) {{\n{tb}{pad}}}");
            if let Some(el) = else_branch {
                let eb =
                    emit_general_stmt(prog, layout, mod_id, el, expected_ret, renames, indent + 2);
                s.push_str(&format!(" else {{\n{eb}{pad}}}"));
            }
            s.push('\n');
            s
        }
        UiStmt::Switch { disc, cases, .. } => {
            let ds = emit_general_expr(prog, layout, mod_id, disc, None, renames);
            let mut s = format!("{pad}switch ({ds}) {{\n");
            for c in cases {
                match &c.test {
                    Some(t) => s.push_str(&format!(
                        "{pad}  case {}: {{\n",
                        emit_general_expr(prog, layout, mod_id, t, None, renames)
                    )),
                    None => s.push_str(&format!("{pad}  default: {{\n")),
                }
                for st in &c.stmts {
                    s.push_str(&emit_general_stmt(
                        prog,
                        layout,
                        mod_id,
                        st,
                        expected_ret,
                        renames,
                        indent + 4,
                    ));
                }
                s.push_str(&format!("{pad}  }}\n"));
            }
            s.push_str(&format!("{pad}}}\n"));
            s
        }
        UiStmt::For {
            init,
            cond,
            update,
            body,
            ..
        } => {
            let is = match init.as_deref() {
                None => String::new(),
                Some(UiForInit::Expr(e)) => {
                    emit_general_expr(prog, layout, mod_id, e, None, renames)
                }
                Some(UiForInit::Var { decls, .. }) => {
                    let parts: Vec<String> = decls
                        .iter()
                        .filter_map(|d| match (&d.pattern, &d.init) {
                            (UiBindingPattern::Ident(n, _), Some(ie)) => Some(format!(
                                "{n} = {}",
                                emit_general_expr(prog, layout, mod_id, ie, None, renames)
                            )),
                            _ => None,
                        })
                        .collect();
                    format!("let {}", parts.join(", "))
                }
            };
            let cs = cond.as_ref().map_or_else(String::new, |c| {
                emit_general_expr(prog, layout, mod_id, c, None, renames)
            });
            let us = update.as_ref().map_or_else(String::new, |u| {
                emit_general_expr(prog, layout, mod_id, u, None, renames)
            });
            let bs = emit_general_stmt(
                prog,
                layout,
                mod_id,
                body,
                expected_ret,
                renames,
                indent + 2,
            );
            format!("{pad}for ({is}; {cs}; {us}) {{\n{bs}{pad}}}\n")
        }
        UiStmt::While { cond, body, .. } => {
            let cs = emit_general_expr(prog, layout, mod_id, cond, None, renames);
            let bs = emit_general_stmt(
                prog,
                layout,
                mod_id,
                body,
                expected_ret,
                renames,
                indent + 2,
            );
            format!("{pad}while ({cs}) {{\n{bs}{pad}}}\n")
        }
        UiStmt::Break(_, _) => format!("{pad}break;\n"),
        UiStmt::Continue(_, _) => format!("{pad}continue;\n"),
        UiStmt::Throw(e, _) => format!(
            "{pad}throw {};\n",
            emit_general_expr(prog, layout, mod_id, e, None, renames)
        ),
        _ => String::new(),
    }
}

pub fn emit_general_expr(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    expr: &UiExpr,
    expected: Option<&ModelType>,
    renames: &BTreeMap<String, String>,
) -> String {
    emit_expr_with_record_and_renames(prog, layout, mod_id, expr, &BTreeMap::new(), renames)
        .pipe_reordered(prog, layout, mod_id, expr, expected, renames)
}

trait PipeReordered {
    fn pipe_reordered(
        self,
        prog: &LinkedProgram,
        layout: &ModelLayout,
        mod_id: ModuleId,
        expr: &UiExpr,
        expected: Option<&ModelType>,
        renames: &BTreeMap<String, String>,
    ) -> String;
}

impl PipeReordered for String {
    fn pipe_reordered(
        self,
        prog: &LinkedProgram,
        layout: &ModelLayout,
        mod_id: ModuleId,
        expr: &UiExpr,
        expected: Option<&ModelType>,
        renames: &BTreeMap<String, String>,
    ) -> String {
        match expr.peel_parens() {
            UiExpr::Object(props, _) => {
                let mut eval = |v: &UiExpr, f_exp: Option<&ModelType>| {
                    emit_general_expr(prog, layout, mod_id, v, f_exp, renames)
                };
                emit_reordered_object_literal(layout, props, expected, &mut eval)
            }
            UiExpr::Array(elems, _) if expected.is_some() => {
                let elem_exp = match expected {
                    Some(ModelType::Array(e)) => Some(e.as_ref()),
                    _ => None,
                };
                let items: Vec<String> = elems
                    .iter()
                    .map(|el| match el {
                        UiArrayElem::Expr(e) => {
                            emit_general_expr(prog, layout, mod_id, e, elem_exp, renames)
                        }
                        UiArrayElem::Spread(e, _) => {
                            format!(
                                "...{}",
                                emit_general_expr(prog, layout, mod_id, e, None, renames)
                            )
                        }
                        UiArrayElem::Hole => String::new(),
                    })
                    .collect();
                format!("[{}]", items.join(", "))
            }
            _ => self,
        }
    }
}

pub fn emit_expr_with_record_and_renames(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    expr: &UiExpr,
    record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
    renames: &BTreeMap<String, String>,
) -> String {
    match expr {
        UiExpr::Null(_) => "null".to_owned(),
        UiExpr::Undefined(_) => "undefined".to_owned(),
        UiExpr::This(_) => "this".to_owned(),
        UiExpr::Bool(b, _) => b.to_string(),
        UiExpr::Number(_, raw, _) => raw.clone(),
        UiExpr::String(s, _) => quote_js_str(s),
        UiExpr::RegExp { pattern, flags, .. } => format!("/{pattern}/{flags}"),
        UiExpr::Template { head, parts, .. } => {
            let mut out = String::from("`");
            push_tpl_escaped(&mut out, head);
            for (pe, tail) in parts {
                out.push_str("${");
                out.push_str(&emit_expr_with_record_and_renames(
                    prog,
                    layout,
                    mod_id,
                    pe,
                    record_rewrites,
                    renames,
                ));
                out.push('}');
                push_tpl_escaped(&mut out, tail);
            }
            out.push('`');
            out
        }
        UiExpr::Ident(name, _) => {
            if let Some(rn) = renames.get(name) {
                return rn.clone();
            }
            match prog.resolve_value(mod_id, name) {
                Some(ResolvedSymbol::Buffer(bid)) => prog.buffers[bid].mangled_name.clone(),
                Some(ResolvedSymbol::Const(cid)) => prog.consts[cid].mangled_name.clone(),
                Some(ResolvedSymbol::Helper(hid)) => prog.helpers[hid].mangled_name.clone(),
                _ => name.clone(),
            }
        }
        UiExpr::Paren(e, _) => format!(
            "({})",
            emit_expr_with_record_and_renames(prog, layout, mod_id, e, record_rewrites, renames)
        ),
        UiExpr::NonNull(e, _) | UiExpr::TypeAs { expr: e, .. } => {
            emit_expr_with_record_and_renames(prog, layout, mod_id, e, record_rewrites, renames)
        }
        UiExpr::Unary {
            op, expr: inner, ..
        } => format!(
            "({}{})",
            op.as_str(),
            emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                inner,
                record_rewrites,
                renames
            )
        ),
        UiExpr::Update {
            op,
            prefix,
            expr: inner,
            ..
        } => {
            let s = emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                inner,
                record_rewrites,
                renames,
            );
            let op_s = if *op == UpdateOp::Inc { "++" } else { "--" };
            if *prefix {
                format!("({op_s}{s})")
            } else {
                format!("({s}{op_s})")
            }
        }
        UiExpr::Binary {
            op, left, right, ..
        } => format!(
            "({} {} {})",
            emit_expr_with_record_and_renames(prog, layout, mod_id, left, record_rewrites, renames),
            op.as_str(),
            emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                right,
                record_rewrites,
                renames
            )
        ),
        UiExpr::Assign {
            op, target, value, ..
        } => format!(
            "({} {} {})",
            emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                target,
                record_rewrites,
                renames
            ),
            op.as_str(),
            emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                value,
                record_rewrites,
                renames
            )
        ),
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => format!(
            "({} ? {} : {})",
            emit_expr_with_record_and_renames(prog, layout, mod_id, cond, record_rewrites, renames),
            emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                then_expr,
                record_rewrites,
                renames
            ),
            emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                else_expr,
                record_rewrites,
                renames
            )
        ),
        UiExpr::Member {
            object,
            prop,
            optional,
            ..
        } => {
            if let UiExpr::Ident(obj_n, _) = object.peel_parens() {
                if let Some(fmap) = record_rewrites.get(obj_n)
                    && let Some(flat_var) = fmap.get(prop)
                {
                    return renames
                        .get(flat_var)
                        .cloned()
                        .unwrap_or_else(|| flat_var.clone());
                }
                if let Some(cv) = prog.lookup_const_enum_member(mod_id, obj_n, prop) {
                    return match cv {
                        crate::engine::compiler::ui::ast::ConstEnumValue::Int(i) => i.to_string(),
                        crate::engine::compiler::ui::ast::ConstEnumValue::Float(f) => f.to_string(),
                        crate::engine::compiler::ui::ast::ConstEnumValue::Str(s) => quote_js_str(s),
                    };
                }
            }
            if let UiExpr::Member {
                object: inner_obj,
                prop: inner_prop,
                ..
            } = object.peel_parens()
                && let UiExpr::Ident(obj_n, _) = inner_obj.peel_parens()
                && let Some(fmap) = record_rewrites.get(obj_n)
                && let Some(flat_var) = fmap.get(&format!("{inner_prop}.{prop}"))
            {
                return renames
                    .get(flat_var)
                    .cloned()
                    .unwrap_or_else(|| flat_var.clone());
            }
            if let Some(sym) = prog.resolve_member_symbol(mod_id, expr) {
                match sym {
                    ResolvedSymbol::Buffer(bid) => return prog.buffers[bid].mangled_name.clone(),
                    ResolvedSymbol::Const(cid) => return prog.consts[cid].mangled_name.clone(),
                    ResolvedSymbol::Helper(hid) => return prog.helpers[hid].mangled_name.clone(),
                    _ => {}
                }
            }
            let os = emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                object,
                record_rewrites,
                renames,
            );
            let dot = if *optional { "?." } else { "." };
            format!("{os}{dot}{prop}")
        }
        UiExpr::Index {
            object,
            index,
            optional,
            ..
        } => {
            let os = emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                object,
                record_rewrites,
                renames,
            );
            let is = emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                index,
                record_rewrites,
                renames,
            );
            if *optional {
                format!("{os}?.[{is}]")
            } else {
                format!("{os}[{is}]")
            }
        }
        UiExpr::Array(elems, _) => {
            let items: Vec<String> = elems
                .iter()
                .map(|el| match el {
                    UiArrayElem::Expr(e) => emit_expr_with_record_and_renames(
                        prog,
                        layout,
                        mod_id,
                        e,
                        record_rewrites,
                        renames,
                    ),
                    UiArrayElem::Spread(e, _) => format!(
                        "...{}",
                        emit_expr_with_record_and_renames(
                            prog,
                            layout,
                            mod_id,
                            e,
                            record_rewrites,
                            renames
                        )
                    ),
                    UiArrayElem::Hole => String::new(),
                })
                .collect();
            format!("[{}]", items.join(", "))
        }
        UiExpr::Object(props, _) => {
            let mut eval = |v: &UiExpr, _f_exp: Option<&ModelType>| {
                emit_expr_with_record_and_renames(prog, layout, mod_id, v, record_rewrites, renames)
            };
            emit_reordered_object_literal(layout, props, None, &mut eval)
        }
        UiExpr::Call {
            callee,
            type_args,
            args,
            optional,
            ..
        } => {
            if let Some(ResolvedSymbol::Intrinsic(intr)) =
                prog.resolve_member_symbol(mod_id, callee)
                && intr == IntrinsicKind::Decode
                && let Some(UiCallArg::Expr(a0)) = args.first()
            {
                let a_s = emit_expr_with_record_and_renames(
                    prog,
                    layout,
                    mod_id,
                    a0,
                    record_rewrites,
                    renames,
                );
                if let Some(ta) = type_args.first()
                    && let Some(mty) = resolve_ui_type_against_layout(prog, layout, mod_id, ta)
                {
                    return format!("__pui_dec_{}({a_s})", mty.codec_slug(&layout.structs));
                }
                return format!("JSON.parse({a_s})");
            }
            let cs = emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                callee,
                record_rewrites,
                renames,
            );
            let as_vec: Vec<String> = args
                .iter()
                .map(|a| match a {
                    UiCallArg::Expr(e) => emit_expr_with_record_and_renames(
                        prog,
                        layout,
                        mod_id,
                        e,
                        record_rewrites,
                        renames,
                    ),
                    UiCallArg::Spread(e, _) => format!(
                        "...{}",
                        emit_expr_with_record_and_renames(
                            prog,
                            layout,
                            mod_id,
                            e,
                            record_rewrites,
                            renames
                        )
                    ),
                })
                .collect();
            let op_c = if *optional { "?.(" } else { "(" };
            format!("{cs}{op_c}{})", as_vec.join(", "))
        }
        UiExpr::New { callee, args, .. } => {
            let cs = emit_expr_with_record_and_renames(
                prog,
                layout,
                mod_id,
                callee,
                record_rewrites,
                renames,
            );
            let as_vec: Vec<String> = args
                .iter()
                .map(|a| match a {
                    UiCallArg::Expr(e) => emit_expr_with_record_and_renames(
                        prog,
                        layout,
                        mod_id,
                        e,
                        record_rewrites,
                        renames,
                    ),
                    UiCallArg::Spread(e, _) => format!(
                        "...{}",
                        emit_expr_with_record_and_renames(
                            prog,
                            layout,
                            mod_id,
                            e,
                            record_rewrites,
                            renames
                        )
                    ),
                })
                .collect();
            format!("(new {cs}({}))", as_vec.join(", "))
        }
        UiExpr::Arrow { params, body, .. } => {
            let ps = emit_param_list_js(prog, layout, mod_id, params, record_rewrites, renames);
            match body {
                UiArrowBody::Expr(be) => {
                    let bs = emit_expr_with_record_and_renames(
                        prog,
                        layout,
                        mod_id,
                        be,
                        record_rewrites,
                        renames,
                    );
                    format!("(({ps}) => ({bs}))")
                }
                UiArrowBody::Block(stmts) => {
                    let mut body_s = String::new();
                    for st in stmts {
                        body_s.push_str(&emit_general_stmt(
                            prog, layout, mod_id, st, None, renames, 2,
                        ));
                    }
                    format!("(({ps}) => {{\n{body_s}}})")
                }
            }
        }
        UiExpr::FnExpr {
            name, params, body, ..
        } => {
            let fn_name = name.as_deref().unwrap_or("");
            let ps = emit_param_list_js(prog, layout, mod_id, params, record_rewrites, renames);
            let mut body_s = String::new();
            for st in body {
                body_s.push_str(&emit_general_stmt(
                    prog, layout, mod_id, st, None, renames, 2,
                ));
            }
            format!("(function {fn_name}({ps}) {{\n{body_s}}})")
        }
        UiExpr::Seq(es, _) => {
            let parts: Vec<String> = es
                .iter()
                .map(|e| {
                    emit_expr_with_record_and_renames(
                        prog,
                        layout,
                        mod_id,
                        e,
                        record_rewrites,
                        renames,
                    )
                })
                .collect();
            format!("({})", parts.join(", "))
        }
        _ => "undefined".to_owned(),
    }
}

fn emit_binding_pat_js(pat: &UiBindingPattern) -> String {
    match pat {
        UiBindingPattern::Ident(n, _) => n.clone(),
        UiBindingPattern::Object(props, _) => {
            let items: Vec<String> = props
                .iter()
                .map(|p| {
                    if p.is_rest {
                        format!("...{}", emit_binding_pat_js(&p.target))
                    } else {
                        let t = emit_binding_pat_js(&p.target);
                        if t == p.key {
                            p.key.clone()
                        } else {
                            format!("{}: {t}", p.key)
                        }
                    }
                })
                .collect();
            format!("{{ {} }}", items.join(", "))
        }
        UiBindingPattern::Array(elems, _) => {
            let items: Vec<String> = elems
                .iter()
                .map(|e| e.as_ref().map_or_else(String::new, emit_binding_pat_js))
                .collect();
            format!("[{}]", items.join(", "))
        }
    }
}

fn emit_param_list_js(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    params: &[crate::engine::compiler::ui::ast::UiParam],
    record_rewrites: &BTreeMap<String, BTreeMap<String, String>>,
    renames: &BTreeMap<String, String>,
) -> String {
    params
        .iter()
        .map(|p| {
            let pat = emit_binding_pat_js(&p.pattern);
            let prefix = if p.is_rest { "..." } else { "" };
            match &p.default {
                Some(def) => {
                    let ds = emit_expr_with_record_and_renames(
                        prog,
                        layout,
                        mod_id,
                        def,
                        record_rewrites,
                        renames,
                    );
                    format!("{prefix}{pat} = {ds}")
                }
                None => format!("{prefix}{pat}"),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn expr_starts_at_draft(expr: &UiExpr, draft_aliases: &BTreeSet<String>) -> bool {
    match expr.peel_parens() {
        UiExpr::Ident(n, _) => draft_aliases.contains(n),
        UiExpr::Member { object, .. } | UiExpr::Index { object, .. } => {
            expr_starts_at_draft(object, draft_aliases)
        }
        _ => false,
    }
}

fn stmts_mention_any(stmts: &[UiStmt], names: &BTreeSet<String>) -> bool {
    stmts.iter().any(|s| match s {
        UiStmt::Block(b, _) => stmts_mention_any(b, names),
        UiStmt::Var { decls, .. } => decls
            .iter()
            .any(|d| d.init.as_ref().is_some_and(|e| expr_mentions_any(e, names))),
        UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) | UiStmt::Throw(e, _) => {
            expr_mentions_any(e, names)
        }
        UiStmt::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            expr_mentions_any(cond, names)
                || stmts_mention_any(std::slice::from_ref(then_branch), names)
                || else_branch
                    .as_deref()
                    .is_some_and(|el| stmts_mention_any(std::slice::from_ref(el), names))
        }
        UiStmt::For {
            cond, update, body, ..
        } => {
            cond.as_ref().is_some_and(|c| expr_mentions_any(c, names))
                || update.as_ref().is_some_and(|u| expr_mentions_any(u, names))
                || stmts_mention_any(std::slice::from_ref(body), names)
        }
        UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
            expr_mentions_any(cond, names) || stmts_mention_any(std::slice::from_ref(body), names)
        }
        _ => false,
    })
}

fn expr_mentions_any(expr: &UiExpr, names: &BTreeSet<String>) -> bool {
    match expr.peel_parens() {
        UiExpr::Ident(n, _) => names.contains(n),
        UiExpr::Member { object, .. }
        | UiExpr::Unary { expr: object, .. }
        | UiExpr::Update { expr: object, .. } => expr_mentions_any(object, names),
        UiExpr::Index { object, index, .. }
        | UiExpr::Binary {
            left: object,
            right: index,
            ..
        }
        | UiExpr::Assign {
            target: object,
            value: index,
            ..
        } => expr_mentions_any(object, names) || expr_mentions_any(index, names),
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            expr_mentions_any(cond, names)
                || expr_mentions_any(then_expr, names)
                || expr_mentions_any(else_expr, names)
        }
        UiExpr::Call { callee, args, .. } | UiExpr::New { callee, args, .. } => {
            expr_mentions_any(callee, names)
                || args.iter().any(|a| match a {
                    UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => expr_mentions_any(e, names),
                })
        }
        UiExpr::Array(elems, _) => elems.iter().any(|el| match el {
            UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) => expr_mentions_any(e, names),
            UiArrayElem::Hole => false,
        }),
        UiExpr::Object(props, _) => props.iter().any(|p| match p {
            UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } => {
                expr_mentions_any(value, names)
            }
            UiObjProp::Method { body, .. } => stmts_mention_any(body, names),
        }),
        UiExpr::Template { parts, .. } => parts.iter().any(|(e, _)| expr_mentions_any(e, names)),
        _ => false,
    }
}

pub fn collect_free_idents_in_expr(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    expr: &UiExpr,
    out: &mut BTreeSet<String>,
) {
    match expr.peel_parens() {
        UiExpr::Ident(name, _) => {
            if prog.resolve_value(mod_id, name).is_none()
                && !matches!(
                    name.as_str(),
                    "Math"
                        | "Number"
                        | "String"
                        | "Boolean"
                        | "Array"
                        | "Object"
                        | "JSON"
                        | "NaN"
                        | "Infinity"
                )
            {
                out.insert(name.clone());
            }
        }
        UiExpr::Member { object, .. }
        | UiExpr::Unary { expr: object, .. }
        | UiExpr::Update { expr: object, .. } => {
            collect_free_idents_in_expr(prog, mod_id, object, out);
        }
        UiExpr::Index { object, index, .. }
        | UiExpr::Binary {
            left: object,
            right: index,
            ..
        }
        | UiExpr::Assign {
            target: object,
            value: index,
            ..
        } => {
            collect_free_idents_in_expr(prog, mod_id, object, out);
            collect_free_idents_in_expr(prog, mod_id, index, out);
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_free_idents_in_expr(prog, mod_id, cond, out);
            collect_free_idents_in_expr(prog, mod_id, then_expr, out);
            collect_free_idents_in_expr(prog, mod_id, else_expr, out);
        }
        UiExpr::Call { callee, args, .. } => {
            collect_free_idents_in_expr(prog, mod_id, callee, out);
            for a in args {
                {
                    let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                    collect_free_idents_in_expr(prog, mod_id, e, out);
                }
            }
        }
        UiExpr::Template { parts, .. } => {
            for (e, _) in parts {
                collect_free_idents_in_expr(prog, mod_id, e, out);
            }
        }
        UiExpr::Object(props, _) => {
            for p in props {
                if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } = p {
                    collect_free_idents_in_expr(prog, mod_id, value, out);
                }
            }
        }
        UiExpr::Array(elems, _) => {
            for el in elems {
                if let UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) = el {
                    collect_free_idents_in_expr(prog, mod_id, e, out);
                }
            }
        }
        _ => {}
    }
}

fn count_stmt_expr_nodes(stmt: &UiStmt) -> usize {
    match stmt {
        UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) | UiStmt::Throw(e, _) => {
            count_expr_nodes(e)
        }
        UiStmt::Var { decls, .. } => decls
            .iter()
            .map(|d| d.init.as_ref().map_or(0, count_expr_nodes))
            .sum(),
        _ => 1,
    }
}

fn count_expr_nodes(expr: &UiExpr) -> usize {
    1 + match expr {
        UiExpr::Paren(e, _)
        | UiExpr::NonNull(e, _)
        | UiExpr::TypeAs { expr: e, .. }
        | UiExpr::Unary { expr: e, .. }
        | UiExpr::Update { expr: e, .. }
        | UiExpr::Member { object: e, .. } => count_expr_nodes(e),
        UiExpr::Index { object, index, .. }
        | UiExpr::Binary {
            left: object,
            right: index,
            ..
        }
        | UiExpr::Assign {
            target: object,
            value: index,
            ..
        } => count_expr_nodes(object) + count_expr_nodes(index),
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => count_expr_nodes(cond) + count_expr_nodes(then_expr) + count_expr_nodes(else_expr),
        UiExpr::Call { callee, args, .. } | UiExpr::New { callee, args, .. } => {
            count_expr_nodes(callee)
                + args
                    .iter()
                    .map(|a| match a {
                        UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => count_expr_nodes(e),
                    })
                    .sum::<usize>()
        }
        UiExpr::Array(elems, _) => elems
            .iter()
            .map(|el| match el {
                UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) => count_expr_nodes(e),
                UiArrayElem::Hole => 0,
            })
            .sum(),
        UiExpr::Object(props, _) => props
            .iter()
            .map(|p| match p {
                UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } => {
                    count_expr_nodes(value)
                }
                UiObjProp::Method { .. } => 1,
            })
            .sum(),
        UiExpr::Template { parts, .. } => parts.iter().map(|(e, _)| count_expr_nodes(e)).sum(),
        _ => 0,
    }
}
