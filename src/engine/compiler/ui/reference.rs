//! Naive Reference View Backend (for Layer 3 semantic differential verification)
//! and deterministic random Perceus-UI program & interaction tape generator
//! (`docs/perceus-ui/quality-and-tooling.md` Sections 1-2).

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::ast::{
    BinaryOp, UiArrowBody, UiBindingPattern, UiCallArg, UiExpr, UiJsxAttr, UiJsxAttrValue,
    UiJsxChild, UiJsxNode, UiObjProp, UiParam, UiStmt,
};
use crate::engine::compiler::ui::model::{ModelLayout, ModelType};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ResolvedSymbol,
};
use crate::engine::compiler::ui::summary::ProgramSummaries;
use crate::engine::compiler::ui::tx::{
    CompiledTransactions, push_tpl_escaped, quote_js_str, sanitize_ident,
};
use crate::engine::compiler::ui::view::{
    ClassCondTerm, CompiledViews, HostEncoding, compile_views, enumerate_class_branches,
    event_kind_code, host_style_prop_id, is_event_attr_name, parse_hex_color,
};

/// Compile the linked UI program using the **Naive Reference Backend**:
/// - Reuses the exact same model schemas, codecs, transactions (`__pui_step`), event handler
///   dispatchers, and subscriptions so every state transition is identical.
/// - Replaces `__pui_view_entry(m)` with an unoptimized full-teardown / full-rebuild renderer
///   that uses ZERO dirty-bit checks, ZERO `NUMS` caches, ZERO `<Show>`/`<Switch>` region
///   caches, and ZERO `<For>` LIS or dirty-row reconcilers!
#[allow(clippy::too_many_arguments)]
pub fn compile_reference_views(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &crate::engine::compiler::ui::dirty::DirtyAllocation,
    tx_out: &CompiledTransactions,
    allowed_capabilities: Option<&BTreeSet<String>>,
) -> CompiledViews {
    // First run the static validator + style table + subscription/handler lowering via `compile_views`
    // so diagnostics, style table IDs, lenses, and subscriptions are 100% consistent; then replace
    // the view tree renderer with the independent naive full-rebuild reference emitter!
    let mut base = compile_views(
        prog,
        layout,
        summaries,
        dirty,
        tx_out,
        HostEncoding::Direct,
        allowed_capabilities,
    );
    if prog
        .diagnostics
        .iter()
        .any(|d| d.severity == crate::engine::compiler::ui::diag::UiSeverity::Error)
    {
        return base;
    }

    let mut ref_ctx = RefViewEmitter {
        prog,
        layout,
        styles: &mut base.styles,
        lenses: &base.lenses,
        hoisted_defs: String::new(),
        handler_cases: Vec::new(),
        next_uid: 0,
        next_handler_id: 10_000,
        scalar_ast_by_ts: BTreeMap::new(),
    };

    let ref_view_ts = ref_ctx.emit_full_rebuild_view();
    let subs_only = extract_reconcile_subs_and_helpers(&base.ts_code, &ref_ctx.handler_cases);

    let mut combined = String::new();
    combined.push_str(&subs_only);
    combined.push('\n');
    combined.push_str(&ref_view_ts);

    // Keep only `__pui_view_entry` (and `__pui_reconcile_subs` if present) in reference view obligations
    base.ownership_obligations
        .retain(|(fname, _, _, _)| fname == "__pui_reconcile_subs");
    if let Some(ref rt) = layout.root_type
        && rt.is_non_scalar_heap()
        && let Some(ref app) = prog.app
        && let ResolvedSymbol::Component(cid) = app.view_sym
    {
        base.ownership_obligations.push((
            "__pui_view_entry".to_owned(),
            prog.components[cid].module_id,
            prog.components[cid].span,
            false,
        ));
    }
    base.ts_code = combined;
    base
}

fn extract_reconcile_subs_and_helpers(opt_view_ts: &str, ref_handlers: &[(u16, String)]) -> String {
    let mut out = String::new();
    // Extract `function __pui_reconcile_subs` from `opt_view_ts`
    if let Some(idx) = opt_view_ts.find("function __pui_reconcile_subs(") {
        let rest = &opt_view_ts[idx..];
        if let Some(end_idx) = rest.find("\nlet __root_inst") {
            out.push_str(&rest[..end_idx]);
            out.push('\n');
        }
    }
    // Extract original `__pui_invokeHandler` cases (from subscriptions) and append reference view handler cases!
    out.push_str(
        "function __pui_invokeHandler(__hid: number, __cinst: number, __ev0: any, __ev1: any): void {\n  if (__hid <= 0) return;\n  const __cnb = __PUI_INST_CNB[__cinst], __csb = __PUI_INST_CSB[__cinst], __lnb = __PUI_INST_LNB[__cinst], __lsb = __PUI_INST_LSB[__cinst];\n",
    );
    // Subscription callback cases in `opt_view_ts` have `__hid < 10000`
    if let Some(start) = opt_view_ts.find("function __pui_invokeHandler(") {
        let after = &opt_view_ts[start..];
        if let Some(body_start) = after.find("const __cnb =")
            && let Some(line_end) = after[body_start..].find('\n')
        {
            let inner_start = body_start + line_end + 1;
            if let Some(fn_end) = after[inner_start..].find("\n}\n") {
                out.push_str(&after[inner_start..inner_start + fn_end]);
                out.push('\n');
            }
        }
    }
    for (hid, hbody) in ref_handlers {
        out.push_str(&format!(
            "  if (__hid === {hid}) {{\n{hbody}    return;\n  }}\n"
        ));
    }
    out.push_str("}\n");
    out
}

#[derive(Clone, Debug)]
enum RefBinding {
    RootSlice {
        expr_ts: String,
        chain: Vec<String>,
        ty: ModelType,
    },
    RowSlice {
        item_ts: String,
        idx_ts: String,
        arr_chain: Vec<String>,
        ty: ModelType,
        key_field: Option<(String, bool)>,
    },
    FoundRow {
        arr_ts: String,
        arr_chain: Vec<String>,
        idx_var: String,
        ty: ModelType,
        key_field: Option<(String, bool)>,
    },
    Scalar {
        expr_ts: String,
        is_string: bool,
    },
    LocalPath {
        path_expr: String,
        fields: BTreeMap<String, RefLocalKind>,
    },
    Handler {
        hid_ts: String,
        cinst_ts: String,
    },
    Slot {
        mod_id: ModuleId,
        env: BTreeMap<String, RefBinding>,
        children: Vec<UiJsxChild>,
        render_arrow: Option<(Vec<UiParam>, UiArrowBody)>,
    },
    Props(BTreeMap<String, RefBinding>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefLocalKind {
    Num,
    Bool,
    Str,
}

struct RefViewEmitter<'a> {
    prog: &'a LinkedProgram,
    layout: &'a ModelLayout,
    styles: &'a mut crate::engine::compiler::ui::view::CompiledStyleTable,
    lenses: &'a [crate::engine::compiler::ui::tx::CompiledLens],
    hoisted_defs: String,
    handler_cases: Vec<(u16, String)>,
    next_uid: usize,
    next_handler_id: u16,
    scalar_ast_by_ts: BTreeMap<String, UiExpr>,
}

impl<'a> RefViewEmitter<'a> {
    fn uid(&mut self) -> usize {
        let u = self.next_uid;
        self.next_uid += 1;
        u
    }

    fn find_lens_id(&self, kind: &crate::engine::compiler::ui::tx::LensKind) -> u16 {
        self.lenses
            .iter()
            .find(|l| &l.kind == kind)
            .map_or(0, |l| l.lens_id)
    }

    fn emit_full_rebuild_view(&mut self) -> String {
        let Some(root_ty) = self.layout.root_type.clone() else {
            return "function __pui_view_entry(_m: any): void {}\n".to_owned();
        };
        let Some(ref app) = self.prog.app else {
            return "function __pui_view_entry(_m: any): void {}\n".to_owned();
        };
        let ResolvedSymbol::Component(root_cid) = app.view_sym else {
            return "function __pui_view_entry(_m: any): void {}\n".to_owned();
        };

        let root_ts = root_ty.ts_type_str(&self.layout.structs);
        let root_comp = &self.prog.components[root_cid];
        let p0_name = root_comp
            .params
            .first()
            .and_then(UiParam::ident_name)
            .unwrap_or("m")
            .to_owned();

        let mut env = BTreeMap::new();
        env.insert(
            p0_name,
            RefBinding::RootSlice {
                expr_ts: "m".to_owned(),
                chain: Vec::new(),
                ty: root_ty,
            },
        );

        let mut render_body = String::new();
        self.emit_ref_stmts(
            root_comp.module_id,
            &root_comp.body,
            &mut env,
            "1",
            "\"r\"",
            "__root_blk",
            &mut render_body,
            4,
        );

        let sub_call = if app.subscriptions_sym.is_some() {
            "  __pui_reconcile_subs(m);\n"
        } else {
            ""
        };

        let mut out = String::new();
        out.push_str(
            "let __ref_top_nodes: number[] = [];\nconst __ref_local_map: any = new Map();\nfunction __ref_appendChild(parent: number, child: number): void {\n  if (parent === 1) __ref_top_nodes.push(child);\n  __pui_rawInsert(parent, child, 0);\n}\nfunction __ref_cx(...parts: any[]): string {\n  let res = \"\";\n  for (let i = 0; i < parts.length; i++) {\n    const p = parts[i];\n    if (typeof p === \"string\" && p.length > 0) {\n      res = res.length === 0 ? p : res + \" \" + p;\n    }\n  }\n  return res;\n}\nfunction __ref_resolveStyle(cls: string, fallbackId: number): number {\n  if (cls.length === 0) return -1;\n  if (typeof (ui as any).__styleId === \"function\") return (ui as any).__styleId(cls);\n  return fallbackId;\n}\n",
        );
        out.push_str(&self.hoisted_defs);
        out.push_str(&format!(
            "function __pui_view_entry(m: {root_ts}): void {{\n  if (m === null) return;\n  for (let __i = 0; __i < __ref_top_nodes.length; __i++) ui.destroyNode(__ref_top_nodes[__i]);\n  __ref_top_nodes = [];\n  __pui_resetAllForRefRebuild();\n  __root_blk: {{\n{render_body}  }}\n{sub_call}  __pui_clearDirty();\n  __pui_view_pass++;\n}}\n"
        ));
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ref_stmts(
        &mut self,
        mod_id: ModuleId,
        stmts: &[UiStmt],
        env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        exit_label: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        for st in stmts {
            match st {
                UiStmt::Empty(_) => {}
                UiStmt::Block(bs, _) => {
                    let mut cenv = env.clone();
                    self.emit_ref_stmts(
                        mod_id, bs, &mut cenv, parent_ts, path_ts, exit_label, out, indent,
                    );
                }
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        let Some(init) = &d.init else {
                            continue;
                        };
                        // `const ui = local({ ... })`
                        if let UiExpr::Call { callee, args, .. } = init.peel_parens()
                            && matches!(
                                self.prog.resolve_member_symbol(mod_id, callee),
                                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Local))
                            )
                            && let UiBindingPattern::Ident(vname, _) = &d.pattern
                            && let Some(UiCallArg::Expr(a0)) = args.first()
                            && let UiExpr::Object(props, _) = a0.peel_parens()
                        {
                            let mut fields = BTreeMap::new();
                            for p in props {
                                if let UiObjProp::KeyVal { key, value, .. } = p {
                                    let mut pre = String::new();
                                    let iv =
                                        self.emit_ref_expr(mod_id, env, value, &mut pre, indent);
                                    out.push_str(&pre);
                                    let k = match value.peel_parens() {
                                        UiExpr::String(_, _) | UiExpr::Template { .. } => {
                                            RefLocalKind::Str
                                        }
                                        UiExpr::Bool(_, _) => RefLocalKind::Bool,
                                        _ => RefLocalKind::Num,
                                    };
                                    out.push_str(&format!(
                                        "{pad}if (!__ref_local_map.has({path_ts} + \":{key}\")) __ref_local_map.set({path_ts} + \":{key}\", {iv});\n"
                                    ));
                                    fields.insert(key.clone(), k);
                                }
                            }
                            env.insert(
                                vname.clone(),
                                RefBinding::LocalPath {
                                    path_expr: path_ts.to_owned(),
                                    fields,
                                },
                            );
                            continue;
                        }

                        // Destructuring `const { a, b } = props`
                        if let UiBindingPattern::Object(pprops, _) = &d.pattern
                            && let UiExpr::Ident(sn, _) = init.peel_parens()
                            && let Some(sb) = env.get(sn).cloned()
                        {
                            match sb {
                                RefBinding::Props(pmap) => {
                                    for pp in pprops {
                                        if let UiBindingPattern::Ident(ln, _) = &pp.target
                                            && let Some(b) = pmap.get(&pp.key)
                                        {
                                            env.insert(ln.clone(), b.clone());
                                        }
                                    }
                                    continue;
                                }
                                RefBinding::RootSlice { expr_ts, chain, ty } => {
                                    for pp in pprops {
                                        if let UiBindingPattern::Ident(ln, _) = &pp.target
                                            && let Some(fty) =
                                                self.layout.resolve_single_field(&ty, &pp.key)
                                        {
                                            let mut fc = chain.clone();
                                            fc.push(pp.key.clone());
                                            env.insert(
                                                ln.clone(),
                                                RefBinding::RootSlice {
                                                    expr_ts: format!("{expr_ts}.{}", pp.key),
                                                    chain: fc,
                                                    ty: fty,
                                                },
                                            );
                                        }
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                        }

                        if let UiBindingPattern::Ident(vname, _) = &d.pattern {
                            if let Some(sb) = self.try_ref_slice(mod_id, env, init) {
                                env.insert(vname.clone(), sb);
                            } else if let UiExpr::Call { callee, args, .. } = init.peel_parens()
                                && let UiExpr::Member {
                                    object: arr_obj,
                                    prop,
                                    optional: false,
                                    ..
                                } = callee.peel_parens()
                                && prop == "find"
                                && let Some(UiCallArg::Expr(pred_arrow)) = args.first()
                                && let Some(RefBinding::RootSlice {
                                    expr_ts: arr_ts,
                                    chain: arr_chain,
                                    ty: ModelType::Array(elem_ty),
                                }) = self.try_ref_slice(mod_id, env, arr_obj)
                                && elem_ty.is_non_scalar_heap()
                            {
                                let u = self.uid();
                                let fidx = format!("__rfidx_{u}");
                                let ivar = format!("__rfi_{u}");
                                let elem_acc = format!("{arr_ts}[{ivar}]");
                                let pred = self.inline_ref_arrow_1(
                                    mod_id,
                                    env,
                                    pred_arrow,
                                    &elem_acc,
                                    &ivar,
                                    &elem_ty,
                                );
                                out.push_str(&format!(
                                    "{pad}let {fidx} = -1; for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({pred}) {{ {fidx} = {ivar}; break; }} }}\n"
                                ));
                                let key_field = self.lenses.iter().find_map(|l| match &l.kind {
                                    crate::engine::compiler::ui::tx::LensKind::ArrayRow {
                                        array_path,
                                        key_field,
                                        ..
                                    } if array_path == &arr_chain && key_field.is_some() => {
                                        key_field.clone()
                                    }
                                    _ => None,
                                });
                                env.insert(
                                    vname.clone(),
                                    RefBinding::FoundRow {
                                        arr_ts,
                                        arr_chain,
                                        idx_var: fidx,
                                        ty: *elem_ty,
                                        key_field,
                                    },
                                );
                            } else {
                                let u = self.uid();
                                let lv = format!("__rl_{}_{u}", sanitize_ident(vname));
                                let mut pre = String::new();
                                let vs = self.emit_ref_expr(mod_id, env, init, &mut pre, indent);
                                out.push_str(&pre);
                                out.push_str(&format!("{pad}const {lv} = {vs};\n"));
                                let is_str = matches!(
                                    init.peel_parens(),
                                    UiExpr::String(_, _) | UiExpr::Template { .. }
                                );
                                env.insert(
                                    vname.clone(),
                                    RefBinding::Scalar {
                                        expr_ts: lv,
                                        is_string: is_str,
                                    },
                                );
                            }
                        }
                    }
                }
                UiStmt::Return(opt, _) => {
                    if let Some(re) = opt {
                        self.emit_ref_render_expr(mod_id, re, env, parent_ts, path_ts, out, indent);
                    }
                    out.push_str(&format!("{pad}break {exit_label};\n"));
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    let mut pre = String::new();
                    let cs = self.emit_ref_expr(mod_id, env, cond, &mut pre, indent);
                    out.push_str(&pre);
                    let mut tenv = env.clone();
                    self.apply_ref_narrowing(&mut tenv, cond);
                    let mut tb = String::new();
                    let tpath = format!("({path_ts} + \"/if1\")");
                    self.emit_ref_stmts(
                        mod_id,
                        std::slice::from_ref(then_branch),
                        &mut tenv,
                        parent_ts,
                        &tpath,
                        exit_label,
                        &mut tb,
                        indent + 2,
                    );
                    out.push_str(&format!("{pad}if ({cs}) {{\n{tb}{pad}}}"));
                    if let Some(el) = else_branch {
                        let mut eenv = env.clone();
                        let mut eb = String::new();
                        let epath = format!("({path_ts} + \"/if0\")");
                        self.emit_ref_stmts(
                            mod_id,
                            std::slice::from_ref(el),
                            &mut eenv,
                            parent_ts,
                            &epath,
                            exit_label,
                            &mut eb,
                            indent + 2,
                        );
                        out.push_str(&format!(" else {{\n{eb}{pad}}}"));
                    }
                    out.push('\n');
                }
                UiStmt::Switch { disc, cases, .. } => {
                    let mut pre = String::new();
                    let ds = self.emit_ref_expr(mod_id, env, disc, &mut pre, indent);
                    out.push_str(&pre);
                    for (ci, c) in cases.iter().enumerate() {
                        let kw = if ci == 0 { "if" } else { "else if" };
                        let mut cenv = env.clone();
                        let cpath = format!("({path_ts} + \"/sw{ci}\")");
                        let mut cb = String::new();
                        if let Some(ref t) = c.test {
                            let eq = UiExpr::Binary {
                                op: BinaryOp::StrictEq,
                                left: Box::new(disc.clone()),
                                right: Box::new(t.clone()),
                                span: t.span(),
                            };
                            self.apply_ref_narrowing(&mut cenv, &eq);
                            let mut tpre = String::new();
                            let ts = self.emit_ref_expr(mod_id, env, t, &mut tpre, indent);
                            out.push_str(&tpre);
                            self.emit_ref_stmts(
                                mod_id,
                                &c.stmts,
                                &mut cenv,
                                parent_ts,
                                &cpath,
                                exit_label,
                                &mut cb,
                                indent + 2,
                            );
                            out.push_str(&format!(
                                "{pad}{kw} (({ds}) === ({ts})) {{\n{cb}{pad}}}\n"
                            ));
                        } else {
                            self.emit_ref_stmts(
                                mod_id,
                                &c.stmts,
                                &mut cenv,
                                parent_ts,
                                &cpath,
                                exit_label,
                                &mut cb,
                                indent + 2,
                            );
                            if ci == 0 {
                                out.push_str(&format!("{pad}{{\n{cb}{pad}}}\n"));
                            } else {
                                out.push_str(&format!("{pad}else {{\n{cb}{pad}}}\n"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_ref_narrowing(&self, env: &mut BTreeMap<String, RefBinding>, cond: &UiExpr) {
        if let UiExpr::Binary {
            op: BinaryOp::StrictEq,
            left,
            right,
            ..
        } = cond.peel_parens()
            && let UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } = left.peel_parens()
            && let UiExpr::String(tag_val, _) = right.peel_parens()
            && let UiExpr::Ident(vname, _) = object.peel_parens()
            && let Some(RefBinding::RootSlice {
                expr_ts,
                chain,
                ty:
                    ModelType::DiscriminatedUnion {
                        tag_field,
                        variants,
                    },
            }) = env.get(vname).cloned()
            && tag_field == *prop
            && let Some((_, sid)) = variants.iter().find(|(t, _)| t == tag_val)
        {
            let vts = self.layout.structs[*sid].ts_name.clone();
            env.insert(
                vname.clone(),
                RefBinding::RootSlice {
                    expr_ts: format!("({expr_ts} as {vts})"),
                    chain,
                    ty: ModelType::Struct(*sid),
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ref_render_expr(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        match expr.peel_parens() {
            UiExpr::Null(_) | UiExpr::Undefined(_) | UiExpr::Bool(false, _) => {}
            UiExpr::Jsx(jn) => {
                self.emit_ref_jsx(mod_id, jn, env, parent_ts, path_ts, out, indent);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                let mut pre = String::new();
                let cs = self.emit_ref_expr(mod_id, env, cond, &mut pre, indent);
                out.push_str(&pre);
                let mut tenv = env.clone();
                self.apply_ref_narrowing(&mut tenv, cond);
                let mut tb = String::new();
                let mut eb = String::new();
                self.emit_ref_render_expr(
                    mod_id,
                    then_expr,
                    &mut tenv,
                    parent_ts,
                    &format!("({path_ts} + \"/t1\")"),
                    &mut tb,
                    indent + 2,
                );
                self.emit_ref_render_expr(
                    mod_id,
                    else_expr,
                    &mut env.clone(),
                    parent_ts,
                    &format!("({path_ts} + \"/t0\")"),
                    &mut eb,
                    indent + 2,
                );
                out.push_str(&format!(
                    "{pad}if ({cs}) {{\n{tb}{pad}}} else {{\n{eb}{pad}}}\n"
                ));
            }
            UiExpr::Binary {
                op: BinaryOp::And,
                left,
                right,
                ..
            } => {
                let mut pre = String::new();
                let cs = self.emit_ref_expr(mod_id, env, left, &mut pre, indent);
                out.push_str(&pre);
                let mut tb = String::new();
                self.emit_ref_render_expr(
                    mod_id,
                    right,
                    &mut env.clone(),
                    parent_ts,
                    &format!("({path_ts} + \"/and\")"),
                    &mut tb,
                    indent + 2,
                );
                out.push_str(&format!("{pad}if ({cs}) {{\n{tb}{pad}}}\n"));
            }
            other => {
                if let UiExpr::Call { callee, args, .. } = other
                    && let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && prop == "map"
                    && let Some(UiCallArg::Expr(arrow)) = args.first()
                    && let UiExpr::Arrow { params, body, .. } = arrow.peel_parens()
                    && let Some((arr_ts, elems)) = resolve_ref_static_const_array(
                        self.prog,
                        mod_id,
                        object,
                        env,
                        &self.scalar_ast_by_ts,
                    )
                {
                    let el_param = params.first().and_then(UiParam::ident_name);
                    let idx_param = params.get(1).and_then(UiParam::ident_name);
                    for (k, elem) in elems.iter().enumerate() {
                        let crate::engine::compiler::ui::ast::UiArrayElem::Expr(item_e) = elem
                        else {
                            continue;
                        };
                        let mut iter_env = env.clone();
                        if let Some(en) = el_param {
                            let pv_item =
                                crate::engine::compiler::ui::view::peel_const_table_expr(item_e);
                            if let UiExpr::Object(obj_props, _) = pv_item {
                                let mut sub_props = BTreeMap::new();
                                for op in obj_props {
                                    if let UiObjProp::KeyVal { key, value, .. } = op {
                                        let pv = crate::engine::compiler::ui::view::peel_const_table_expr(value);
                                        let (ets, is_str) = match pv {
                                            UiExpr::String(s, sp) => {
                                                let q = quote_js_str(s);
                                                self.scalar_ast_by_ts
                                                    .insert(q.clone(), UiExpr::String(s.clone(), *sp));
                                                (q, true)
                                            }
                                            UiExpr::Number(n, raw, sp) => {
                                                self.scalar_ast_by_ts.insert(
                                                    raw.clone(),
                                                    UiExpr::Number(*n, raw.clone(), *sp),
                                                );
                                                (raw.clone(), false)
                                            }
                                            UiExpr::Bool(b, sp) => {
                                                let bs =
                                                    if *b { "true" } else { "false" }.to_owned();
                                                self.scalar_ast_by_ts
                                                    .insert(bs.clone(), UiExpr::Bool(*b, *sp));
                                                (bs, false)
                                            }
                                            _ => (format!("{arr_ts}[{k}].{key}"), false),
                                        };
                                        sub_props.insert(
                                            key.clone(),
                                            RefBinding::Scalar {
                                                expr_ts: ets,
                                                is_string: is_str,
                                            },
                                        );
                                    }
                                }
                                iter_env.insert(en.to_owned(), RefBinding::Props(sub_props));
                            } else {
                                let ets = format!("{arr_ts}[{k}]");
                                let is_str = matches!(pv_item, UiExpr::String(..));
                                self.scalar_ast_by_ts.insert(ets.clone(), pv_item.clone());
                                iter_env.insert(
                                    en.to_owned(),
                                    RefBinding::Scalar {
                                        expr_ts: ets,
                                        is_string: is_str,
                                    },
                                );
                            }
                        }
                        if let Some(inm) = idx_param {
                            iter_env.insert(
                                inm.to_owned(),
                                RefBinding::Scalar {
                                    expr_ts: k.to_string(),
                                    is_string: false,
                                },
                            );
                        }
                        let mpath = format!("({path_ts} + \"/m{k}\")");
                        self.emit_ref_arrow_body(
                            mod_id, body, &mut iter_env, parent_ts, &mpath, out, indent,
                        );
                    }
                    return;
                }
                if let UiExpr::Call { callee, args, .. } = other
                    && let Some((smod, mut senv, _children, Some((params, body)))) =
                        self.try_ref_slot(env, callee)
                {
                    for (pi, p) in params.iter().enumerate() {
                        if let Some(pn) = p.ident_name()
                            && let Some(UiCallArg::Expr(ae)) = args.get(pi)
                        {
                            if let Some(sb) = self.try_ref_slice(mod_id, env, ae) {
                                senv.insert(pn.to_owned(), sb);
                            } else {
                                let mut pre = String::new();
                                let vs = self.emit_ref_expr(mod_id, env, ae, &mut pre, indent);
                                out.push_str(&pre);
                                senv.insert(
                                    pn.to_owned(),
                                    RefBinding::Scalar {
                                        expr_ts: vs,
                                        is_string: false,
                                    },
                                );
                            }
                        }
                    }
                    self.emit_ref_arrow_body(
                        smod, &body, &mut senv, parent_ts, path_ts, out, indent,
                    );
                    return;
                }
                if let Some((smod, mut senv, children, rarrow)) = self.try_ref_slot(env, other) {
                    if let Some((params, body)) = rarrow {
                        let _ = params;
                        self.emit_ref_arrow_body(
                            smod, &body, &mut senv, parent_ts, path_ts, out, indent,
                        );
                    } else {
                        self.emit_ref_children(
                            smod, &children, &mut senv, parent_ts, path_ts, out, indent,
                        );
                    }
                    return;
                }
                if is_missing_ref_prop(env, other) {
                    return;
                }
                let u = self.uid();
                let nv = format!("__rtn_{u}");
                let mut pre = String::new();
                let vs = self.emit_ref_expr(mod_id, env, other, &mut pre, indent);
                out.push_str(&pre);
                out.push_str(&format!(
                    "{pad}const {nv} = ui.createNode(1);\n{pad}ui.setText({nv}, \"\" + ({vs}));\n{pad}__ref_appendChild({parent_ts}, {nv});\n"
                ));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ref_arrow_body(
        &mut self,
        mod_id: ModuleId,
        body: &UiArrowBody,
        env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        match body {
            UiArrowBody::Expr(e) => {
                self.emit_ref_render_expr(mod_id, e, env, parent_ts, path_ts, out, indent);
            }
            UiArrowBody::Block(bs) => {
                let u = self.uid();
                let lbl = format!("__ablk_{u}");
                let mut inner = String::new();
                self.emit_ref_stmts(
                    mod_id,
                    bs,
                    env,
                    parent_ts,
                    path_ts,
                    &lbl,
                    &mut inner,
                    indent + 2,
                );
                out.push_str(&format!("{pad}{lbl}: {{\n{inner}{pad}}}\n"));
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn emit_ref_jsx(
        &mut self,
        mod_id: ModuleId,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let Some(tag) = node.tag.as_deref() else {
            self.emit_ref_children(mod_id, &node.children, env, parent_ts, path_ts, out, indent);
            return;
        };

        let resolved = if let Some((ns, m)) = tag.split_once('.') {
            self.prog.resolve_value(mod_id, ns).and_then(|s| match s {
                ResolvedSymbol::Namespace(tm) => {
                    self.prog.modules[tm].value_exports.get(m).cloned()
                }
                _ => None,
            })
        } else {
            self.prog.resolve_value(mod_id, tag)
        };

        match resolved {
            Some(ResolvedSymbol::Intrinsic(ik)) if ik.host_node_type().is_some() => {
                let htype = ik.host_node_type().unwrap_or(0);
                let u = self.uid();
                let nv = format!("__rel_{u}");
                out.push_str(&format!("{pad}const {nv} = ui.createNode({htype});\n"));

                for attr in &node.attrs {
                    let UiJsxAttr::Named { name, value, .. } = attr else {
                        continue;
                    };
                    if name == "class" || name == "className" {
                        match value {
                            UiJsxAttrValue::String(s, sp) => {
                                let (canon, sid) = self.canonical_class_and_id(mod_id, *sp, s);
                                if sid >= 0 {
                                    out.push_str(&format!(
                                        "{pad}{{ const __sid = __ref_resolveStyle({}, {sid}); if (__sid >= 0) ui.setStyle({nv}, __sid); }}\n",
                                        quote_js_str(&canon)
                                    ));
                                }
                            }
                            UiJsxAttrValue::Expr(e, sp) => {
                                let mut prog_cl = self.prog.clone();
                                prog_cl.diagnostics.clear();
                                if let Some(branches) =
                                    enumerate_class_branches(&mut prog_cl, mod_id, e, *sp)
                                    && prog_cl.diagnostics.is_empty()
                                {
                                    let mut items = Vec::new();
                                    for (conds, cls) in branches {
                                        let (canon, sid) =
                                            self.canonical_class_and_id(mod_id, *sp, &cls);
                                        items.push((conds, canon, sid));
                                    }
                                    let (pre, sel_cls, sel_id) =
                                        self.emit_ref_class_select(mod_id, env, &items, indent);
                                    out.push_str(&pre);
                                    out.push_str(&format!(
                                        "{pad}{{ const __sid = __ref_resolveStyle({sel_cls}, {sel_id}); if (__sid >= 0) ui.setStyle({nv}, __sid); }}\n"
                                    ));
                                } else {
                                    let mut pre = String::new();
                                    let vs = self.emit_ref_expr(mod_id, env, e, &mut pre, indent);
                                    out.push_str(&pre);
                                    out.push_str(&format!(
                                        "{pad}{{ const __rc = {vs}; const __cn = typeof __rc === \"string\" ? __rc.trim().replace(/\\s+/g, \" \") : \"\"; const __sid = __ref_resolveStyle(__cn, -1); if (__sid >= 0) ui.setStyle({nv}, __sid); }}\n"
                                    ));
                                }
                            }
                            _ => {}
                        }
                    } else if name == "style" {
                        if let UiJsxAttrValue::Expr(e, _) = value
                            && let UiExpr::Object(props, _) = e.peel_parens()
                        {
                            for p in props {
                                if let UiObjProp::KeyVal {
                                    key, value: pval, ..
                                } = p
                                    && let Some(pid) = host_style_prop_id(key)
                                {
                                    if let UiExpr::String(s, _) = pval.peel_parens()
                                        && let Some(c) = parse_hex_color(s)
                                    {
                                        out.push_str(&format!(
                                            "{pad}ui.setProp({nv}, {pid}, {c});\n"
                                        ));
                                    } else {
                                        let mut pre = String::new();
                                        let vs =
                                            self.emit_ref_expr(mod_id, env, pval, &mut pre, indent);
                                        out.push_str(&pre);
                                        out.push_str(&format!(
                                            "{pad}ui.setProp({nv}, {pid}, +({vs}));\n"
                                        ));
                                    }
                                }
                            }
                        }
                    } else if name == "src"
                        && matches!(ik, IntrinsicKind::ElemImage | IntrinsicKind::ElemSprite)
                    {
                        match value {
                            UiJsxAttrValue::String(s, _) => {
                                let tid = self.styles.intern_image_resource(s);
                                out.push_str(&format!("{pad}ui.setImage({nv}, {tid});\n"));
                            }
                            UiJsxAttrValue::Expr(e, _) => {
                                let mut pre = String::new();
                                let vs = self.emit_ref_expr(mod_id, env, e, &mut pre, indent);
                                out.push_str(&pre);
                                out.push_str(&format!("{pad}ui.setImage({nv}, +({vs}));\n"));
                            }
                            _ => {}
                        }
                    } else if name == "value" && ik == IntrinsicKind::ElemTextInput {
                        match value {
                            UiJsxAttrValue::String(s, _) => {
                                out.push_str(&format!(
                                    "{pad}ui.setText({nv}, {});\n",
                                    quote_js_str(s)
                                ));
                            }
                            UiJsxAttrValue::Expr(e, _) => {
                                let mut pre = String::new();
                                let vs = self.emit_ref_expr(mod_id, env, e, &mut pre, indent);
                                out.push_str(&pre);
                                out.push_str(&format!("{pad}ui.setText({nv}, \"\" + ({vs}));\n"));
                            }
                            _ => {}
                        }
                    } else if name == "focusable" {
                        match value {
                            UiJsxAttrValue::BoolShorthand => {
                                out.push_str(&format!(
                                    "{pad}ui.setProp({nv}, 32, 1);\n{pad}__pui_regFocusable({nv}, 1);\n"
                                ));
                            }
                            UiJsxAttrValue::Expr(e, _) => {
                                let mut pre = String::new();
                                let vs = self.emit_ref_expr(mod_id, env, e, &mut pre, indent);
                                out.push_str(&pre);
                                out.push_str(&format!(
                                    "{pad}{{ const __f = ({vs}) ? 1 : 0; ui.setProp({nv}, 32, __f); __pui_regFocusable({nv}, __f); }}\n"
                                ));
                            }
                            _ => {}
                        }
                    } else if name == "debugName" {
                        if let UiJsxAttrValue::String(s, _) = value {
                            out.push_str(&format!(
                                "{pad}__pui_setDebugName({nv}, {});\n",
                                quote_js_str(s)
                            ));
                        }
                    } else if is_event_attr_name(name)
                        && let UiJsxAttrValue::Expr(e, _) = value
                    {
                        let evk = event_kind_code(name);
                        let (hid_s, cinst_s) = self.emit_ref_handler(mod_id, e, env, out, indent);
                        out.push_str(&format!(
                            "{pad}__pui_bindHit({nv}, {evk}, {hid_s}, {cinst_s});\n"
                        ));
                    }
                }

                // Children
                if ik == IntrinsicKind::ElemText
                    && node
                        .children
                        .iter()
                        .all(|c| !matches!(c, UiJsxChild::Element(_)))
                {
                    if node.children.is_empty() {
                        out.push_str(&format!("{pad}ui.setText({nv}, \"\");\n"));
                    } else {
                        let mut parts = Vec::new();
                        for c in &node.children {
                            match c {
                                UiJsxChild::Text(t, _) => parts.push(quote_js_str(t)),
                                UiJsxChild::Expr { expr, .. } => {
                                    let mut pre = String::new();
                                    let vs =
                                        self.emit_ref_expr(mod_id, env, expr, &mut pre, indent);
                                    out.push_str(&pre);
                                    parts.push(format!("(\"\" + ({vs}))"));
                                }
                                UiJsxChild::Element(_) => {}
                            }
                        }
                        out.push_str(&format!("{pad}ui.setText({nv}, {});\n", parts.join(" + ")));
                    }
                } else {
                    self.emit_ref_children(
                        mod_id,
                        &node.children,
                        env,
                        &nv,
                        &format!("({path_ts} + \"/e{u}\")"),
                        out,
                        indent,
                    );
                }
                out.push_str(&format!("{pad}__ref_appendChild({parent_ts}, {nv});\n"));
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionShow)) => {
                let mut when_e = None;
                let mut fb_e = None;
                for attr in &node.attrs {
                    if let UiJsxAttr::Named { name, value, .. } = attr {
                        if name == "when"
                            && let UiJsxAttrValue::Expr(e, _) = value
                        {
                            when_e = Some(e.clone());
                        } else if name == "fallback" {
                            match value {
                                UiJsxAttrValue::Jsx(jn) => {
                                    fb_e = Some(UiExpr::Jsx(jn.clone()));
                                }
                                UiJsxAttrValue::Expr(e, _) => fb_e = Some(e.clone()),
                                UiJsxAttrValue::String(s, sp) => {
                                    fb_e = Some(UiExpr::String(s.clone(), *sp));
                                }
                                UiJsxAttrValue::BoolShorthand => {}
                            }
                        }
                    }
                }
                if let Some(we) = when_e {
                    let mut pre = String::new();
                    let cs = self.emit_ref_expr(mod_id, env, &we, &mut pre, indent);
                    out.push_str(&pre);
                    let mut tenv = env.clone();
                    let mut tb = String::new();
                    if node.children.len() == 1
                        && let UiJsxChild::Expr { expr, .. } = &node.children[0]
                        && let UiExpr::Arrow { params, body, .. } = expr.peel_parens()
                    {
                        if let Some(p0) = params.first().and_then(UiParam::ident_name) {
                            if let UiExpr::Ident(wn, _) = we.peel_parens()
                                && let Some(RefBinding::FoundRow {
                                    arr_ts,
                                    arr_chain,
                                    idx_var,
                                    ty,
                                    key_field,
                                }) = tenv.get(wn).cloned()
                            {
                                tenv.insert(
                                    p0.to_owned(),
                                    RefBinding::RowSlice {
                                        item_ts: format!("{arr_ts}[{idx_var}]"),
                                        idx_ts: idx_var,
                                        arr_chain,
                                        ty,
                                        key_field,
                                    },
                                );
                            } else if let Some(mut sb) = self.try_ref_slice(mod_id, &tenv, &we) {
                                if let RefBinding::RootSlice { ref mut ty, .. } = sb
                                    && let ModelType::Nullable(inner) = ty.clone()
                                {
                                    *ty = *inner;
                                }
                                tenv.insert(p0.to_owned(), sb);
                            } else {
                                tenv.insert(
                                    p0.to_owned(),
                                    RefBinding::Scalar {
                                        expr_ts: format!("({cs})!"),
                                        is_string: false,
                                    },
                                );
                            }
                        }
                        self.emit_ref_arrow_body(
                            mod_id,
                            body,
                            &mut tenv,
                            parent_ts,
                            &format!("({path_ts} + \"/sh1\")"),
                            &mut tb,
                            indent + 2,
                        );
                    } else {
                        self.emit_ref_children(
                            mod_id,
                            &node.children,
                            &mut tenv,
                            parent_ts,
                            &format!("({path_ts} + \"/sh1\")"),
                            &mut tb,
                            indent + 2,
                        );
                    }
                    out.push_str(&format!("{pad}if ({cs}) {{\n{tb}{pad}}}"));
                    if let Some(fb) = fb_e {
                        let mut eb = String::new();
                        self.emit_ref_render_expr(
                            mod_id,
                            &fb,
                            &mut env.clone(),
                            parent_ts,
                            &format!("({path_ts} + \"/sh0\")"),
                            &mut eb,
                            indent + 2,
                        );
                        out.push_str(&format!(" else {{\n{eb}{pad}}}"));
                    }
                    out.push('\n');
                }
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionSwitch)) => {
                let mut first = true;
                for (mi, ch) in node.children.iter().enumerate() {
                    if let UiJsxChild::Element(mn) = ch {
                        let mut we = None;
                        for attr in &mn.attrs {
                            if let UiJsxAttr::Named {
                                name,
                                value: UiJsxAttrValue::Expr(e, _),
                                ..
                            } = attr
                                && name == "when"
                            {
                                we = Some(e.clone());
                            }
                        }
                        if let Some(w) = we {
                            let mut pre = String::new();
                            let cs = self.emit_ref_expr(mod_id, env, &w, &mut pre, indent);
                            out.push_str(&pre);
                            let kw = if first { "if" } else { "else if" };
                            first = false;
                            let mut mb = String::new();
                            self.emit_ref_children(
                                mod_id,
                                &mn.children,
                                &mut env.clone(),
                                parent_ts,
                                &format!("({path_ts} + \"/m{mi}\")"),
                                &mut mb,
                                indent + 2,
                            );
                            out.push_str(&format!("{pad}{kw} ({cs}) {{\n{mb}{pad}}}\n"));
                        }
                    }
                }
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionFor)) => {
                self.emit_ref_for(mod_id, node, env, parent_ts, path_ts, out, indent);
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionIndex)) => {
                self.emit_ref_index(mod_id, node, env, parent_ts, path_ts, out, indent);
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionVirtualList)) => {
                let u = self.uid();
                let sv = format!("__rvl_{u}");
                out.push_str(&format!("{pad}const {sv} = ui.createNode(0);\n"));
                self.emit_ref_for(mod_id, node, env, &sv, path_ts, out, indent);
                out.push_str(&format!("{pad}__ref_appendChild({parent_ts}, {sv});\n"));
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionPortal)) => {
                self.emit_ref_children(mod_id, &node.children, env, "1", path_ts, out, indent);
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionDefer)) => {
                let mut db = String::new();
                self.emit_ref_children(
                    mod_id,
                    &node.children,
                    &mut env.clone(),
                    parent_ts,
                    &format!("({path_ts} + \"/def\")"),
                    &mut db,
                    indent + 2,
                );
                out.push_str(&format!(
                    "{pad}if (__pui_view_pass === 0) {{ __pui_defer_pending = 1; }} else {{\n{db}{pad}}}\n"
                ));
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionErrorBoundary)) => {
                let mut fb_e = None;
                for attr in &node.attrs {
                    if let UiJsxAttr::Named { name, value, .. } = attr
                        && name == "fallback"
                    {
                        match value {
                            UiJsxAttrValue::Jsx(jn) => fb_e = Some(UiExpr::Jsx(jn.clone())),
                            UiJsxAttrValue::Expr(e, _) => fb_e = Some(e.clone()),
                            _ => {}
                        }
                    }
                }
                let mut mb = String::new();
                self.emit_ref_children(
                    mod_id,
                    &node.children,
                    &mut env.clone(),
                    parent_ts,
                    &format!("({path_ts} + \"/eb\")"),
                    &mut mb,
                    indent + 2,
                );
                let mut fb_ts = String::new();
                if let Some(fb) = fb_e {
                    self.emit_ref_render_expr(
                        mod_id,
                        &fb,
                        &mut env.clone(),
                        parent_ts,
                        &format!("({path_ts} + \"/ebfb\")"),
                        &mut fb_ts,
                        indent + 2,
                    );
                }
                out.push_str(&format!(
                    "{pad}try {{\n{mb}{pad}}} catch (__err) {{\n{pad}  __pui_reportError(__err);\n{fb_ts}{pad}}}\n"
                ));
            }
            Some(ResolvedSymbol::Component(cid)) => {
                self.emit_ref_component(mod_id, cid, node, env, parent_ts, path_ts, out, indent);
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ref_children(
        &mut self,
        mod_id: ModuleId,
        children: &[UiJsxChild],
        env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        for (ci, c) in children.iter().enumerate() {
            let cpath = format!("({path_ts} + \"/{ci}\")");
            match c {
                UiJsxChild::Text(t, _) => {
                    let u = self.uid();
                    let nv = format!("__rst_{u}");
                    out.push_str(&format!(
                        "{pad}const {nv} = ui.createNode(1);\n{pad}ui.setText({nv}, {});\n{pad}__ref_appendChild({parent_ts}, {nv});\n",
                        quote_js_str(t)
                    ));
                }
                UiJsxChild::Element(jn) => {
                    self.emit_ref_jsx(mod_id, jn, env, parent_ts, &cpath, out, indent);
                }
                UiJsxChild::Expr { expr, .. } => {
                    self.emit_ref_render_expr(mod_id, expr, env, parent_ts, &cpath, out, indent);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn emit_ref_for(
        &mut self,
        mod_id: ModuleId,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let mut each_e = None;
        let mut key_e = None;
        let mut where_e = None;
        let mut order_e = None;
        for attr in &node.attrs {
            if let UiJsxAttr::Named {
                name,
                value: UiJsxAttrValue::Expr(e, _),
                ..
            } = attr
            {
                match name.as_str() {
                    "each" => each_e = Some(e.clone()),
                    "key" => key_e = Some(e.clone()),
                    "where" => where_e = Some(e.clone()),
                    "order" => order_e = Some(e.clone()),
                    _ => {}
                }
            }
        }
        if let Some(ref ee) = each_e.clone()
            && let UiExpr::Call { callee, args, .. } = ee.peel_parens()
            && matches!(
                self.prog.resolve_member_symbol(mod_id, callee),
                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Select))
            )
            && let Some(UiCallArg::Expr(ba)) = args.first()
        {
            each_e = Some(ba.clone());
            if let Some(UiCallArg::Expr(opts)) = args.get(1)
                && let UiExpr::Object(ps, _) = opts.peel_parens()
            {
                for p in ps {
                    if let UiObjProp::KeyVal { key, value, .. } = p {
                        if key == "where" && where_e.is_none() {
                            where_e = Some(value.clone());
                        } else if key == "order" && order_e.is_none() {
                            order_e = Some(value.clone());
                        }
                    }
                }
            }
        }

        let Some(ee) = each_e else {
            return;
        };
        let Some(UiJsxChild::Expr { expr: ch_arrow, .. }) = node
            .children
            .iter()
            .find(|c| matches!(c, UiJsxChild::Expr { .. }))
        else {
            return;
        };
        let UiExpr::Arrow { params, body, .. } = ch_arrow.peel_parens() else {
            return;
        };
        let p0 = params
            .first()
            .and_then(UiParam::ident_name)
            .unwrap_or("__it")
            .to_owned();
        let p1 = params
            .get(1)
            .and_then(UiParam::ident_name)
            .map(str::to_owned);

        let u = self.uid();
        let mut pre = String::new();
        let arr_ts = self.emit_ref_expr(mod_id, env, &ee, &mut pre, indent);
        out.push_str(&pre);

        let (arr_chain, elem_ty) = self
            .extract_ref_chain_and_type(env, &ee)
            .and_then(|(ch, t)| match t {
                ModelType::Array(el) => Some((ch, *el)),
                _ => None,
            })
            .unwrap_or_else(|| (Vec::new(), ModelType::Number));

        let key_field = extract_ref_key_field(self.layout, &elem_ty, &key_e).or_else(|| {
            crate::engine::compiler::ui::tx::infer_default_key_field(self.layout, &elem_ty)
        });

        let vv = format!("__rf_vis_{u}");
        out.push_str(&format!("{pad}{{\n{pad}  const {vv}: number[] = [];\n"));
        if let Some(ref wa) = where_e {
            let elem_ri = format!("{arr_ts}[__ri]");
            let pred = self.inline_ref_arrow_1(mod_id, env, wa, &elem_ri, "__ri", &elem_ty);
            out.push_str(&format!(
                "{pad}  for (let __ri = 0; __ri < {arr_ts}.length; __ri++) {{ if ({pred}) {vv}.push(__ri); }}\n"
            ));
        } else {
            out.push_str(&format!(
                "{pad}  for (let __ri = 0; __ri < {arr_ts}.length; __ri++) {vv}.push(__ri);\n"
            ));
        }
        if let Some(ref oa) = order_e {
            let elem_a = format!("{arr_ts}[{vv}[__sj]]");
            let elem_b = format!("{arr_ts}[__sv]");
            let cmp = self.inline_ref_arrow_2(mod_id, env, oa, &elem_a, &elem_b, &elem_ty);
            out.push_str(&format!(
                "{pad}  for (let __si = 1; __si < {vv}.length; __si++) {{ const __sv = {vv}[__si]; let __sj = __si - 1; while (__sj >= 0) {{ if (({cmp}) > 0) {{ {vv}[__sj + 1] = {vv}[__sj]; __sj--; }} else break; }} {vv}[__sj + 1] = __sv; }}\n"
            ));
        }

        let elem_vi = format!("{arr_ts}[{vv}[__vi]]");
        let kexpr = match &key_e {
            Some(ka) => self.inline_ref_arrow_1(mod_id, env, ka, &elem_vi, "__vi", &elem_ty),
            None => key_field
                .as_ref()
                .map_or_else(|| "__vi".to_owned(), |(k, _)| format!("{elem_vi}.{k}")),
        };
        out.push_str(&format!(
            "{pad}  const __rkeys_{u}: any[] = [];\n{pad}  for (let __vi = 0; __vi < {vv}.length; __vi++) {{ __rkeys_{u}.push({kexpr}); }}\n{pad}  __pui_checkUniqueKeys(__rkeys_{u});\n"
        ));

        let raw_var = format!("__rf_raw_{u}");
        let vis_var = format!("__rf_vi_{u}");
        let item_acc = format!("{arr_ts}[{raw_var}]");
        let mut renv = env.clone();
        renv.insert(
            p0,
            RefBinding::RowSlice {
                item_ts: item_acc,
                idx_ts: raw_var.clone(),
                arr_chain,
                ty: elem_ty,
                key_field,
            },
        );
        if let Some(inm) = p1 {
            renv.insert(
                inm,
                RefBinding::Scalar {
                    expr_ts: vis_var.clone(),
                    is_string: false,
                },
            );
        }
        let mut rbody = String::new();
        let rpath = format!("({path_ts} + \"/k:\" + __rkeys_{u}[{vis_var}])");
        self.emit_ref_arrow_body(
            mod_id,
            body,
            &mut renv,
            parent_ts,
            &rpath,
            &mut rbody,
            indent + 4,
        );
        out.push_str(&format!(
            "{pad}  for (let {vis_var} = 0; {vis_var} < {vv}.length; {vis_var}++) {{\n{pad}    const {raw_var} = {vv}[{vis_var}];\n{rbody}{pad}  }}\n{pad}}}\n"
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ref_index(
        &mut self,
        mod_id: ModuleId,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let mut each_e = None;
        for attr in &node.attrs {
            if let UiJsxAttr::Named {
                name,
                value: UiJsxAttrValue::Expr(e, _),
                ..
            } = attr
                && name == "each"
            {
                each_e = Some(e.clone());
            }
        }
        let Some(ee) = each_e else {
            return;
        };
        let Some(UiJsxChild::Expr { expr: ch_arrow, .. }) = node
            .children
            .iter()
            .find(|c| matches!(c, UiJsxChild::Expr { .. }))
        else {
            return;
        };
        let UiExpr::Arrow { params, body, .. } = ch_arrow.peel_parens() else {
            return;
        };
        let p0 = params
            .first()
            .and_then(UiParam::ident_name)
            .unwrap_or("__v")
            .to_owned();
        let p1 = params
            .get(1)
            .and_then(UiParam::ident_name)
            .map(str::to_owned);

        let u = self.uid();
        let mut pre = String::new();
        let arr_ts = self.emit_ref_expr(mod_id, env, &ee, &mut pre, indent);
        out.push_str(&pre);

        let av = format!("__ri_arr_{u}");
        let iv = format!("__ri_i_{u}");
        let vv = format!("__ri_v_{u}");
        let mut renv = env.clone();
        renv.insert(
            p0,
            RefBinding::Scalar {
                expr_ts: vv.clone(),
                is_string: false,
            },
        );
        if let Some(inm) = p1 {
            renv.insert(
                inm,
                RefBinding::Scalar {
                    expr_ts: iv.clone(),
                    is_string: false,
                },
            );
        }
        let mut rbody = String::new();
        let rpath = format!("({path_ts} + \"/idx:\" + {iv})");
        self.emit_ref_arrow_body(
            mod_id,
            body,
            &mut renv,
            parent_ts,
            &rpath,
            &mut rbody,
            indent + 4,
        );
        out.push_str(&format!(
            "{pad}{{ const {av} = {arr_ts}; for (let {iv} = 0; {iv} < {av}.length; {iv}++) {{ const {vv} = {av}[{iv}];\n{rbody}{pad}}} }}\n"
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ref_component(
        &mut self,
        caller_mod: ModuleId,
        cid: usize,
        node: &UiJsxNode,
        caller_env: &mut BTreeMap<String, RefBinding>,
        parent_ts: &str,
        path_ts: &str,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let comp = self.prog.components[cid].clone();
        let u = self.uid();
        let mut pmap = BTreeMap::new();

        for attr in &node.attrs {
            let UiJsxAttr::Named { name, value, .. } = attr else {
                continue;
            };
            match value {
                UiJsxAttrValue::BoolShorthand => {
                    pmap.insert(
                        name.clone(),
                        RefBinding::Scalar {
                            expr_ts: "true".to_owned(),
                            is_string: false,
                        },
                    );
                }
                UiJsxAttrValue::String(s, _) => {
                    pmap.insert(
                        name.clone(),
                        RefBinding::Scalar {
                            expr_ts: quote_js_str(s),
                            is_string: true,
                        },
                    );
                }
                UiJsxAttrValue::Jsx(jn) => {
                    pmap.insert(
                        name.clone(),
                        RefBinding::Slot {
                            mod_id: caller_mod,
                            env: caller_env.clone(),
                            children: vec![UiJsxChild::Element(jn.clone())],
                            render_arrow: None,
                        },
                    );
                }
                UiJsxAttrValue::Expr(e, _) => {
                    if is_event_attr_name(name) {
                        let (hs, cs) =
                            self.emit_ref_handler(caller_mod, e, caller_env, out, indent);
                        let hv = format!("__rh_{u}_{}", sanitize_ident(name));
                        let cv = format!("__rc_{u}_{}", sanitize_ident(name));
                        out.push_str(&format!("{pad}const {hv} = {hs}; const {cv} = {cs};\n"));
                        pmap.insert(
                            name.clone(),
                            RefBinding::Handler {
                                hid_ts: hv,
                                cinst_ts: cv,
                            },
                        );
                    } else if let UiExpr::Arrow { params, body, .. } = e.peel_parens() {
                        pmap.insert(
                            name.clone(),
                            RefBinding::Slot {
                                mod_id: caller_mod,
                                env: caller_env.clone(),
                                children: Vec::new(),
                                render_arrow: Some((params.clone(), body.clone())),
                            },
                        );
                    } else if let Some(sb) = self.try_ref_slice(caller_mod, caller_env, e) {
                        pmap.insert(name.clone(), sb);
                    } else {
                        let pv = format!("__rp_{u}_{}", sanitize_ident(name));
                        let mut pre = String::new();
                        let vs = self.emit_ref_expr(caller_mod, caller_env, e, &mut pre, indent);
                        out.push_str(&pre);
                        out.push_str(&format!("{pad}const {pv} = {vs};\n"));
                        let is_str = matches!(
                            e.peel_parens(),
                            UiExpr::String(_, _) | UiExpr::Template { .. }
                        );
                        self.scalar_ast_by_ts.insert(pv.clone(), e.clone());
                        pmap.insert(
                            name.clone(),
                            RefBinding::Scalar {
                                expr_ts: pv,
                                is_string: is_str,
                            },
                        );
                    }
                }
            }
        }

        if !node.children.is_empty() {
            let rarrow = if node.children.len() == 1
                && let UiJsxChild::Expr { expr, .. } = &node.children[0]
                && let UiExpr::Arrow { params, body, .. } = expr.peel_parens()
            {
                Some((params.clone(), body.clone()))
            } else {
                None
            };
            pmap.insert(
                "children".to_owned(),
                RefBinding::Slot {
                    mod_id: caller_mod,
                    env: caller_env.clone(),
                    children: node.children.clone(),
                    render_arrow: rarrow,
                },
            );
        }

        let mut cenv = BTreeMap::new();
        if let Some(p0) = comp.params.first() {
            match &p0.pattern {
                UiBindingPattern::Ident(pn, _) => {
                    if let Some(pty) = &p0.ty
                        && crate::engine::compiler::ui::model::is_focus_wrapper(pty)
                        && pmap.len() == 1
                        && let Some((_, v)) = pmap.iter().next()
                    {
                        cenv.insert(pn.clone(), v.clone());
                    } else {
                        cenv.insert(pn.clone(), RefBinding::Props(pmap));
                    }
                }
                UiBindingPattern::Object(ps, _) => {
                    for pp in ps {
                        if let UiBindingPattern::Ident(ln, _) = &pp.target
                            && let Some(v) = pmap.get(&pp.key)
                        {
                            cenv.insert(ln.clone(), v.clone());
                        }
                    }
                }
                UiBindingPattern::Array(_, _) => {}
            }
        }

        let outer_cenv = cenv.clone();
        let mut cbody = String::new();
        let cpar = format!("__rcpar_{u}");
        let cpath_var = format!("__rcpath_{u}");
        let cpath_expr = format!("({path_ts} + \"/c{cid}_{u}\")");
        let clbl = format!("__cblk_{u}");
        self.emit_ref_stmts(
            comp.module_id,
            &comp.body,
            &mut cenv,
            &cpar,
            &cpath_var,
            &clbl,
            &mut cbody,
            4,
        );
        if let Some(mut extra_locals) = collect_ref_hoisted_locals(&outer_cenv, &cbody) {
            extra_locals.retain(|id| id != &cpar && id != &cpath_var);
            if extra_locals.len() <= 6 {
                let root_ts = self
                    .layout
                    .root_type
                    .as_ref()
                    .map_or_else(|| "any".to_owned(), |rt| rt.ts_type_str(&self.layout.structs));
                let extra_params: String = extra_locals
                    .iter()
                    .map(|id| format!(", {id}: any"))
                    .collect();
                let extra_args: String = extra_locals.iter().map(|id| format!(", {id}")).collect();
                let fn_name = format!("__ref_comp_{u}");
                self.hoisted_defs.push_str(&format!(
                    "function {fn_name}(m: {root_ts}, {cpar}: number, {cpath_var}: string{extra_params}): void {{\n  if (m === null) return;\n  {clbl}: {{\n{cbody}  }}\n}}\n"
                ));
                out.push_str(&format!(
                    "{pad}{fn_name}(m, {parent_ts}, {cpath_expr}{extra_args});\n"
                ));
                return;
            }
        }
        out.push_str(&format!(
            "{pad}{{ const {cpar} = {parent_ts}, {cpath_var} = {cpath_expr};\n{pad}{clbl}: {{\n{cbody}{pad}}}\n{pad}}}\n"
        ));
    }

    fn canonical_class_and_id(&mut self, mod_id: ModuleId, sp: Span, raw: &str) -> (String, i32) {
        let mut dummy_prog = self.prog.clone();
        let sid = self
            .styles
            .validate_and_intern(&mut dummy_prog, mod_id, sp, raw);
        let canon = if sid >= 0 {
            self.styles
                .entries
                .get(sid as usize)
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        };
        (canon, sid)
    }

    fn emit_ref_class_select(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, RefBinding>,
        items: &[(Vec<ClassCondTerm>, String, i32)],
        indent: usize,
    ) -> (String, String, String) {
        let mut pre = String::new();
        let mut cls_e = "\"\"".to_owned();
        let mut id_e = "-1".to_owned();
        for (conds, canon, sid) in items.iter().rev() {
            let q = quote_js_str(canon);
            if conds.is_empty() {
                cls_e = q;
                id_e = sid.to_string();
            } else {
                let mut terms = Vec::new();
                for ct in conds {
                    let ts = self.emit_ref_expr(mod_id, env, &ct.expr, &mut pre, indent);
                    terms.push(if ct.negated {
                        format!("!({ts})")
                    } else {
                        format!("Boolean({ts})")
                    });
                }
                let cond_join = terms.join(" && ");
                cls_e = format!("(({cond_join}) ? {q} : {cls_e})");
                id_e = format!("(({cond_join}) ? {sid} : {id_e})");
            }
        }
        (pre, cls_e, id_e)
    }

    fn emit_ref_handler(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        env: &BTreeMap<String, RefBinding>,
        out: &mut String,
        indent: usize,
    ) -> (String, String) {
        let pad = " ".repeat(indent);
        // Forwarded handler prop
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => {
                if let Some(RefBinding::Handler { hid_ts, cinst_ts }) = env.get(n) {
                    return (hid_ts.clone(), cinst_ts.clone());
                }
            }
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(RefBinding::Props(pm)) = env.get(on)
                    && let Some(RefBinding::Handler { hid_ts, cinst_ts }) = pm.get(prop)
                {
                    return (hid_ts.clone(), cinst_ts.clone());
                }
            }
            _ => {}
        }

        let UiExpr::Arrow { params, body, .. } = expr.peel_parens() else {
            return ("0".to_owned(), "0".to_owned());
        };
        let hid = self.next_handler_id;
        self.next_handler_id += 1;
        let u = self.uid();
        let cinst = format!("__rhc_{u}");

        // Capture needed values in a fresh sub-cap instance `__pui_allocSubCap(nNum, nStr)`
        let mut cnum = 0usize;
        let mut cstr = 0usize;
        let mut cap_writes = String::new();
        let mut henv: BTreeMap<String, RefHandlerCap> = BTreeMap::new();
        for (pi, p) in params.iter().enumerate() {
            if let Some(pn) = p.ident_name() {
                henv.insert(
                    pn.to_owned(),
                    RefHandlerCap::Ev(if pi == 0 { "__ev0" } else { "__ev1" }),
                );
            }
        }
        for (k, b) in env {
            if henv.contains_key(k) {
                continue;
            }
            self.capture_ref_binding(
                k,
                b,
                &cinst,
                &mut cnum,
                &mut cstr,
                &mut cap_writes,
                &mut henv,
                &pad,
            );
        }

        out.push_str(&format!(
            "{pad}const {cinst} = __pui_allocSubCap({cnum}, {cstr});\n{cap_writes}"
        ));

        let mut hbody = String::new();
        let mut hlocals = BTreeMap::new();
        match body {
            UiArrowBody::Expr(be) => {
                self.emit_ref_h_action(mod_id, be, &henv, &hlocals, &mut hbody, 4);
            }
            UiArrowBody::Block(bs) => {
                self.emit_ref_h_stmts(mod_id, bs, &henv, &mut hlocals, &mut hbody, 4);
            }
        }
        self.handler_cases.push((hid, hbody));
        (hid.to_string(), cinst)
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_ref_binding(
        &mut self,
        name: &str,
        b: &RefBinding,
        cinst: &str,
        cnum: &mut usize,
        cstr: &mut usize,
        writes: &mut String,
        henv: &mut BTreeMap<String, RefHandlerCap>,
        pad: &str,
    ) {
        use crate::engine::compiler::ui::tx::LensKind;
        match b {
            RefBinding::RootSlice { chain, .. } => {
                let lk = if chain.is_empty() {
                    LensKind::Root
                } else {
                    LensKind::StructPath(chain.clone())
                };
                henv.insert(
                    name.to_owned(),
                    RefHandlerCap::StaticLens(self.find_lens_id(&lk)),
                );
            }
            RefBinding::RowSlice {
                item_ts,
                idx_ts,
                arr_chain,
                ty,
                key_field,
            } => {
                let lid = self
                    .lenses
                    .iter()
                    .find(|l| {
                        matches!(&l.kind, LensKind::ArrayRow { array_path, key_field: kf, .. } if *array_path == *arr_chain && *kf == *key_field)
                    })
                    .map_or(0, |l| l.lens_id);
                let hs = *cnum;
                *cnum += 1;
                writes.push_str(&format!(
                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{cinst}] + {hs}] = {idx_ts};\n"
                ));
                let mut rkn = None;
                let mut rks = None;
                match key_field {
                    Some((kn, false)) => {
                        let s = *cnum;
                        *cnum += 1;
                        writes.push_str(&format!(
                            "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{cinst}] + {s}] = {item_ts}.{kn};\n"
                        ));
                        rkn = Some(s);
                    }
                    Some((kn, true)) => {
                        let s = *cstr;
                        *cstr += 1;
                        writes.push_str(&format!(
                            "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{cinst}] + {s}] = {item_ts}.{kn};\n"
                        ));
                        rks = Some(s);
                    }
                    None => {}
                }
                let mut fcaps = BTreeMap::new();
                if let ModelType::Struct(sid) = ty {
                    for sf in &self.layout.structs[*sid].fields {
                        if sf.ty.is_scalar_or_string() {
                            if matches!(sf.ty, ModelType::String | ModelType::StringEnum(_)) {
                                let s = *cstr;
                                *cstr += 1;
                                writes.push_str(&format!(
                                    "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{cinst}] + {s}] = {item_ts}.{};\n",
                                    sf.name
                                ));
                                fcaps.insert(sf.name.clone(), (s, true));
                            } else {
                                let s = *cnum;
                                *cnum += 1;
                                let v = if sf.ty == ModelType::Boolean {
                                    format!("({item_ts}.{} ? 1 : 0)", sf.name)
                                } else {
                                    format!("+({item_ts}.{})", sf.name)
                                };
                                writes.push_str(&format!(
                                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{cinst}] + {s}] = {v};\n"
                                ));
                                fcaps.insert(sf.name.clone(), (s, false));
                            }
                        }
                    }
                }
                henv.insert(
                    name.to_owned(),
                    RefHandlerCap::Row {
                        lid,
                        hs,
                        rkn,
                        rks,
                        fcaps,
                    },
                );
            }
            RefBinding::Scalar { expr_ts, is_string } => {
                if *is_string {
                    let s = *cstr;
                    *cstr += 1;
                    writes.push_str(&format!(
                        "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{cinst}] + {s}] = \"\" + ({expr_ts});\n"
                    ));
                    henv.insert(name.to_owned(), RefHandlerCap::CStr(s));
                } else {
                    let s = *cnum;
                    *cnum += 1;
                    writes.push_str(&format!(
                        "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{cinst}] + {s}] = +({expr_ts});\n"
                    ));
                    henv.insert(name.to_owned(), RefHandlerCap::CNum(s));
                }
            }
            RefBinding::LocalPath { path_expr, fields } => {
                let s = *cstr;
                *cstr += 1;
                writes.push_str(&format!(
                    "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{cinst}] + {s}] = {path_expr};\n"
                ));
                henv.insert(name.to_owned(), RefHandlerCap::Local(s, fields.clone()));
            }
            RefBinding::Handler { hid_ts, cinst_ts } => {
                let hs = *cnum;
                let cs = *cnum + 1;
                *cnum += 2;
                writes.push_str(&format!(
                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{cinst}] + {hs}] = {hid_ts};\n{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{cinst}] + {cs}] = {cinst_ts};\n"
                ));
                henv.insert(name.to_owned(), RefHandlerCap::HProp(hs, cs));
            }
            RefBinding::Props(pm) => {
                let mut sub = BTreeMap::new();
                for (pk, pv) in pm {
                    self.capture_ref_binding(pk, pv, cinst, cnum, cstr, writes, &mut sub, pad);
                }
                henv.insert(name.to_owned(), RefHandlerCap::Props(sub));
            }
            RefBinding::Slot { .. } | RefBinding::FoundRow { .. } => {}
        }
    }

    fn emit_ref_h_stmts(
        &self,
        mod_id: ModuleId,
        stmts: &[UiStmt],
        henv: &BTreeMap<String, RefHandlerCap>,
        hlocals: &mut BTreeMap<String, String>,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        for st in stmts {
            match st {
                UiStmt::Block(bs, _) => {
                    self.emit_ref_h_stmts(mod_id, bs, henv, hlocals, out, indent)
                }
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let (UiBindingPattern::Ident(n, _), Some(init)) = (&d.pattern, &d.init) {
                            let vs = self.emit_ref_h_scalar(mod_id, init, henv, hlocals);
                            let lv = format!("__rhl_{}", sanitize_ident(n));
                            out.push_str(&format!("{pad}let {lv} = {vs};\n"));
                            hlocals.insert(n.clone(), lv);
                        }
                    }
                }
                UiStmt::Expr(e, _) => self.emit_ref_h_action(mod_id, e, henv, hlocals, out, indent),
                UiStmt::Return(opt, _) => {
                    if let Some(e) = opt {
                        self.emit_ref_h_action(mod_id, e, henv, hlocals, out, indent);
                    }
                    out.push_str(&format!("{pad}return;\n"));
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    let cs = self.emit_ref_h_scalar(mod_id, cond, henv, hlocals);
                    let mut tb = String::new();
                    self.emit_ref_h_stmts(
                        mod_id,
                        std::slice::from_ref(then_branch),
                        henv,
                        &mut hlocals.clone(),
                        &mut tb,
                        indent + 2,
                    );
                    out.push_str(&format!("{pad}if ({cs}) {{\n{tb}{pad}}}"));
                    if let Some(el) = else_branch {
                        let mut eb = String::new();
                        self.emit_ref_h_stmts(
                            mod_id,
                            std::slice::from_ref(el),
                            henv,
                            &mut hlocals.clone(),
                            &mut eb,
                            indent + 2,
                        );
                        out.push_str(&format!(" else {{\n{eb}{pad}}}"));
                    }
                    out.push('\n');
                }
                _ => {}
            }
        }
    }

    fn emit_ref_h_action(
        &self,
        mod_id: ModuleId,
        expr: &UiExpr,
        henv: &BTreeMap<String, RefHandlerCap>,
        hlocals: &BTreeMap<String, String>,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        match expr.peel_parens() {
            UiExpr::Call { callee, args, .. } => {
                if let Some(ResolvedSymbol::Tx(tid)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    let tx_id = self.prog.txs[tid].tx_id;
                    let (lens, rkn, rks, rh) = args
                        .first()
                        .and_then(|a| match a {
                            UiCallArg::Expr(e) => Some(self.resolve_ref_h_lens(e, henv)),
                            UiCallArg::Spread(_, _) => None,
                        })
                        .unwrap_or_else(|| {
                            (
                                "0".to_owned(),
                                "0".to_owned(),
                                "\"\"".to_owned(),
                                "-1".to_owned(),
                            )
                        });
                    let (nums, strs) = self.pack_ref_tx_args(
                        mod_id,
                        tid,
                        &args[1.min(args.len())..],
                        henv,
                        hlocals,
                    );
                    out.push_str(&format!(
                        "{pad}__pui_q_push({tx_id}, {lens}, {rkn}, {rks}, {rh}, {nums}, {strs});\n"
                    ));
                    return;
                }
                if let Some((hs, cs)) = resolve_ref_hprop(callee, henv) {
                    let e0 = args
                        .first()
                        .and_then(|a| match a {
                            UiCallArg::Expr(e) => {
                                Some(self.emit_ref_h_scalar(mod_id, e, henv, hlocals))
                            }
                            UiCallArg::Spread(_, _) => None,
                        })
                        .unwrap_or_else(|| "0".to_owned());
                    let e1 = args
                        .get(1)
                        .and_then(|a| match a {
                            UiCallArg::Expr(e) => {
                                Some(self.emit_ref_h_scalar(mod_id, e, henv, hlocals))
                            }
                            UiCallArg::Spread(_, _) => None,
                        })
                        .unwrap_or_else(|| "0".to_owned());
                    out.push_str(&format!(
                        "{pad}__pui_invokeHandler(__PUI_CAP_NUM[__cnb + {hs}], __PUI_CAP_NUM[__cnb + {cs}], {e0}, {e1});\n"
                    ));
                    return;
                }
            }
            UiExpr::Assign {
                op, target, value, ..
            } => {
                if let UiExpr::Member {
                    object,
                    prop,
                    optional: false,
                    ..
                } = target.peel_parens()
                    && let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(RefHandlerCap::Local(pslot, fmap)) = henv.get(on)
                    && let Some(&k) = fmap.get(prop)
                {
                    let rhs = self.emit_ref_h_scalar(mod_id, value, henv, hlocals);
                    let key_ts = format!("(__PUI_CAP_STR[__csb + {pslot}] + \":{prop}\")");
                    let cur = format!("__ref_local_map.get({key_ts})");
                    let next = match (op.to_binary(), k) {
                        (Some(bop), _) => format!("({cur} {} ({rhs}))", bop.as_str()),
                        (None, RefLocalKind::Bool) => format!("Boolean({rhs})"),
                        (None, RefLocalKind::Str) => format!("(\"\" + ({rhs}))"),
                        (None, RefLocalKind::Num) => format!("+({rhs})"),
                    };
                    out.push_str(&format!(
                        "{pad}__ref_local_map.set({key_ts}, {next});\n{pad}__pui_local_dirty = 1;\n"
                    ));
                    return;
                }
            }
            _ => {}
        }
        let s = self.emit_ref_h_scalar(mod_id, expr, henv, hlocals);
        out.push_str(&format!("{pad}{s};\n"));
    }

    fn pack_ref_tx_args(
        &self,
        mod_id: ModuleId,
        tid: usize,
        call_args: &[UiCallArg],
        henv: &BTreeMap<String, RefHandlerCap>,
        hlocals: &BTreeMap<String, String>,
    ) -> (String, String) {
        use crate::engine::compiler::ui::model::{
            FlatArgShape, FlatScalarKind, classify_flat_arg_type,
        };
        let mut nums = Vec::new();
        let mut strs = Vec::new();
        let tx_mod = self.prog.txs[tid].module_id;
        for (ai, p) in self.prog.txs[tid].arg_params.iter().enumerate() {
            let Some(UiCallArg::Expr(ce)) = call_args.get(ai) else {
                break;
            };
            let push_sk = |vts: String,
                           sk: FlatScalarKind,
                           nums: &mut Vec<String>,
                           strs: &mut Vec<String>| {
                match sk {
                    FlatScalarKind::Number | FlatScalarKind::NullableNumber => {
                        nums.push(format!("+({vts})"));
                    }
                    FlatScalarKind::Boolean => nums.push(format!("(({vts}) ? 1 : 0)")),
                    FlatScalarKind::String => strs.push(format!("(\"\" + ({vts}))")),
                    FlatScalarKind::NullableString => {
                        nums.push(format!("(({vts}) === null ? 0 : 1)"));
                        strs.push(format!("(({vts}) === null ? \"\" : (\"\" + ({vts})))"));
                    }
                }
            };
            match p
                .ty
                .as_ref()
                .and_then(|t| classify_flat_arg_type(self.prog, tx_mod, t))
            {
                Some(FlatArgShape::Record(fields)) => {
                    if let UiExpr::Object(ops, _) = ce.peel_parens() {
                        for (fname, fk) in fields {
                            let ve = ops.iter().find_map(|op| match op {
                                UiObjProp::KeyVal { key, value, .. } if *key == fname => {
                                    Some(value)
                                }
                                _ => None,
                            });
                            let vts = ve.map_or_else(
                                || "0".to_owned(),
                                |v| self.emit_ref_h_scalar(mod_id, v, henv, hlocals),
                            );
                            push_sk(vts, fk, &mut nums, &mut strs);
                        }
                    } else {
                        let rts = self.emit_ref_h_scalar(mod_id, ce, henv, hlocals);
                        for (fname, fk) in fields {
                            let fts = if let Some((p1, p2)) = fname.split_once('.') {
                                let def = match fk {
                                    FlatScalarKind::String => "\"\"",
                                    FlatScalarKind::NullableString => "null",
                                    _ => "0",
                                };
                                format!("(({rts}).{p1} != null ? ({rts}).{p1}.{p2} : {def})")
                            } else {
                                format!("({rts}).{fname}")
                            };
                            push_sk(fts, fk, &mut nums, &mut strs);
                        }
                    }
                }
                Some(FlatArgShape::Number) => {
                    push_sk(
                        self.emit_ref_h_scalar(mod_id, ce, henv, hlocals),
                        FlatScalarKind::Number,
                        &mut nums,
                        &mut strs,
                    );
                }
                Some(FlatArgShape::Boolean) => {
                    push_sk(
                        self.emit_ref_h_scalar(mod_id, ce, henv, hlocals),
                        FlatScalarKind::Boolean,
                        &mut nums,
                        &mut strs,
                    );
                }
                Some(FlatArgShape::String) => {
                    push_sk(
                        self.emit_ref_h_scalar(mod_id, ce, henv, hlocals),
                        FlatScalarKind::String,
                        &mut nums,
                        &mut strs,
                    );
                }
                None => nums.push(format!(
                    "+({})",
                    self.emit_ref_h_scalar(mod_id, ce, henv, hlocals)
                )),
            }
        }
        (
            format!("[{}]", nums.join(", ")),
            format!("[{}]", strs.join(", ")),
        )
    }

    fn resolve_ref_h_lens(
        &self,
        target: &UiExpr,
        henv: &BTreeMap<String, RefHandlerCap>,
    ) -> (String, String, String, String) {
        use crate::engine::compiler::ui::tx::LensKind;
        match target.peel_parens() {
            UiExpr::Ident(n, _) => match henv.get(n) {
                Some(RefHandlerCap::StaticLens(lid)) => (
                    lid.to_string(),
                    "0".to_owned(),
                    "\"\"".to_owned(),
                    "-1".to_owned(),
                ),
                Some(RefHandlerCap::Row {
                    lid, hs, rkn, rks, ..
                }) => (
                    lid.to_string(),
                    rkn.map_or_else(|| "0".to_owned(), |s| format!("__PUI_CAP_NUM[__cnb + {s}]")),
                    rks.map_or_else(
                        || "\"\"".to_owned(),
                        |s| format!("__PUI_CAP_STR[__csb + {s}]"),
                    ),
                    format!("__PUI_CAP_NUM[__cnb + {hs}]"),
                ),
                _ => (
                    "0".to_owned(),
                    "0".to_owned(),
                    "\"\"".to_owned(),
                    "-1".to_owned(),
                ),
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(RefHandlerCap::Props(pm)) = henv.get(on)
                    && let Some(hc) = pm.get(prop)
                {
                    let mut m = BTreeMap::new();
                    m.insert(prop.clone(), hc.clone());
                    return self
                        .resolve_ref_h_lens(&UiExpr::Ident(prop.clone(), target.span()), &m);
                }
                let mut chain = Vec::new();
                let mut cur = target.peel_parens();
                while let UiExpr::Member {
                    object: o,
                    prop: p,
                    optional: false,
                    ..
                } = cur
                {
                    chain.push(p.clone());
                    cur = o.peel_parens();
                }
                chain.reverse();
                if let UiExpr::Ident(rn, _) = cur
                    && let Some(RefHandlerCap::StaticLens(base)) = henv.get(rn)
                    && let Some(bl) = self.lenses.get(*base as usize)
                {
                    let mut fc = match &bl.kind {
                        LensKind::Root => Vec::new(),
                        LensKind::StructPath(c) => c.clone(),
                        LensKind::ArrayRow { .. } => Vec::new(),
                    };
                    fc.extend(chain);
                    let lid = self.find_lens_id(&LensKind::StructPath(fc));
                    return (
                        lid.to_string(),
                        "0".to_owned(),
                        "\"\"".to_owned(),
                        "-1".to_owned(),
                    );
                }
                (
                    "0".to_owned(),
                    "0".to_owned(),
                    "\"\"".to_owned(),
                    "-1".to_owned(),
                )
            }
            _ => (
                "0".to_owned(),
                "0".to_owned(),
                "\"\"".to_owned(),
                "-1".to_owned(),
            ),
        }
    }

    fn emit_ref_h_scalar(
        &self,
        mod_id: ModuleId,
        expr: &UiExpr,
        henv: &BTreeMap<String, RefHandlerCap>,
        hlocals: &BTreeMap<String, String>,
    ) -> String {
        match expr.peel_parens() {
            UiExpr::Null(_) => "null".to_owned(),
            UiExpr::Undefined(_) => "undefined".to_owned(),
            UiExpr::Bool(b, _) => b.to_string(),
            UiExpr::Number(_, raw, _) => raw.clone(),
            UiExpr::String(s, _) => quote_js_str(s),
            UiExpr::Ident(n, _) => {
                if let Some(lv) = hlocals.get(n) {
                    return lv.clone();
                }
                match henv.get(n) {
                    Some(RefHandlerCap::Ev(ev)) => (*ev).to_owned(),
                    Some(RefHandlerCap::CNum(s)) => format!("__PUI_CAP_NUM[__cnb + {s}]"),
                    Some(RefHandlerCap::CStr(s)) => format!("__PUI_CAP_STR[__csb + {s}]"),
                    _ => match self.prog.resolve_value(mod_id, n) {
                        Some(ResolvedSymbol::Const(cid)) => {
                            self.prog.consts[cid].mangled_name.clone()
                        }
                        Some(ResolvedSymbol::Helper(hid)) => {
                            self.prog.helpers[hid].mangled_name.clone()
                        }
                        _ => n.clone(),
                    },
                }
            }
            UiExpr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens() {
                    if let Some(RefHandlerCap::Local(ps, _)) = henv.get(on) {
                        return format!(
                            "__ref_local_map.get(__PUI_CAP_STR[__csb + {ps}] + \":{prop}\")"
                        );
                    }
                    if let Some(RefHandlerCap::Row { fcaps, .. }) = henv.get(on)
                        && let Some(&(s, is_s)) = fcaps.get(prop)
                    {
                        return if is_s {
                            format!("__PUI_CAP_STR[__csb + {s}]")
                        } else {
                            format!("__PUI_CAP_NUM[__cnb + {s}]")
                        };
                    }
                    if let Some(RefHandlerCap::Props(pm)) = henv.get(on) {
                        match pm.get(prop) {
                            Some(RefHandlerCap::CNum(s)) => {
                                return format!("__PUI_CAP_NUM[__cnb + {s}]");
                            }
                            Some(RefHandlerCap::CStr(s)) => {
                                return format!("__PUI_CAP_STR[__csb + {s}]");
                            }
                            _ => {}
                        }
                    }
                }
                let os = self.emit_ref_h_scalar(mod_id, object, henv, hlocals);
                format!("{os}{}{prop}", if *optional { "?." } else { "." })
            }
            UiExpr::Unary {
                op, expr: inner, ..
            } => format!(
                "({}{})",
                op.as_str(),
                self.emit_ref_h_scalar(mod_id, inner, henv, hlocals)
            ),
            UiExpr::Binary {
                op, left, right, ..
            } => format!(
                "({} {} {})",
                self.emit_ref_h_scalar(mod_id, left, henv, hlocals),
                op.as_str(),
                self.emit_ref_h_scalar(mod_id, right, henv, hlocals)
            ),
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => format!(
                "({} ? {} : {})",
                self.emit_ref_h_scalar(mod_id, cond, henv, hlocals),
                self.emit_ref_h_scalar(mod_id, then_expr, henv, hlocals),
                self.emit_ref_h_scalar(mod_id, else_expr, henv, hlocals)
            ),
            UiExpr::Call { callee, args, .. } => {
                let cs = self.emit_ref_h_scalar(mod_id, callee, henv, hlocals);
                let as_: Vec<String> = args
                    .iter()
                    .filter_map(|a| match a {
                        UiCallArg::Expr(e) => {
                            Some(self.emit_ref_h_scalar(mod_id, e, henv, hlocals))
                        }
                        UiCallArg::Spread(_, _) => None,
                    })
                    .collect();
                format!("{cs}({})", as_.join(", "))
            }
            _ => "0".to_owned(),
        }
    }

    fn emit_ref_expr(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, RefBinding>,
        expr: &UiExpr,
        pre: &mut String,
        indent: usize,
    ) -> String {
        let pad = " ".repeat(indent);
        match expr.peel_parens() {
            UiExpr::Null(_) => "null".to_owned(),
            UiExpr::Undefined(_) => "undefined".to_owned(),
            UiExpr::Bool(b, _) => b.to_string(),
            UiExpr::Number(_, raw, _) => raw.clone(),
            UiExpr::String(s, _) => quote_js_str(s),
            UiExpr::Template { head, parts, .. } => {
                let mut out = String::from("`");
                push_tpl_escaped(&mut out, head);
                for (pe, tail) in parts {
                    let s = self.emit_ref_expr(mod_id, env, pe, pre, indent);
                    out.push_str("${");
                    out.push_str(&s);
                    out.push('}');
                    push_tpl_escaped(&mut out, tail);
                }
                out.push('`');
                out
            }
            UiExpr::Ident(n, _) => match env.get(n) {
                Some(
                    RefBinding::RootSlice { expr_ts, .. } | RefBinding::Scalar { expr_ts, .. },
                ) => expr_ts.clone(),
                Some(RefBinding::RowSlice { item_ts, .. }) => item_ts.clone(),
                Some(RefBinding::FoundRow { idx_var, .. }) => format!("({idx_var} >= 0)"),
                _ => match self.prog.resolve_value(mod_id, n) {
                    Some(ResolvedSymbol::Buffer(bid)) => {
                        self.prog.buffers[bid].mangled_name.clone()
                    }
                    Some(ResolvedSymbol::Const(cid)) => self.prog.consts[cid].mangled_name.clone(),
                    Some(ResolvedSymbol::Helper(hid)) => {
                        self.prog.helpers[hid].mangled_name.clone()
                    }
                    _ => n.clone(),
                },
            },
            UiExpr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens() {
                    if let Some(RefBinding::Props(pm)) = env.get(on) {
                        return match pm.get(prop) {
                            Some(
                                RefBinding::RootSlice { expr_ts, .. }
                                | RefBinding::Scalar { expr_ts, .. },
                            ) => expr_ts.clone(),
                            Some(RefBinding::RowSlice { item_ts, .. }) => item_ts.clone(),
                            Some(RefBinding::FoundRow { idx_var, .. }) => {
                                format!("({idx_var} >= 0)")
                            }
                            None => "undefined".to_owned(),
                            Some(_) => "0".to_owned(),
                        };
                    }
                    if let Some(RefBinding::LocalPath { path_expr, .. }) = env.get(on) {
                        return format!("__ref_local_map.get({path_expr} + \":{prop}\")");
                    }
                    if let Some(cv) = self.prog.lookup_const_enum_member(mod_id, on, prop) {
                        return match cv {
                            crate::engine::compiler::ui::ast::ConstEnumValue::Int(i) => {
                                i.to_string()
                            }
                            crate::engine::compiler::ui::ast::ConstEnumValue::Float(f) => {
                                f.to_string()
                            }
                            crate::engine::compiler::ui::ast::ConstEnumValue::Str(s) => {
                                quote_js_str(s)
                            }
                        };
                    }
                }
                let os = self.emit_ref_expr(mod_id, env, object, pre, indent);
                format!("{os}{}{prop}", if *optional { "?." } else { "." })
            }
            UiExpr::Index {
                object,
                index,
                optional,
                ..
            } => {
                let os = self.emit_ref_expr(mod_id, env, object, pre, indent);
                let is = self.emit_ref_expr(mod_id, env, index, pre, indent);
                if *optional {
                    format!("{os}?.[{is}]")
                } else {
                    format!("{os}[{is}]")
                }
            }
            UiExpr::Unary {
                op, expr: inner, ..
            } => format!(
                "({}{})",
                op.as_str(),
                self.emit_ref_expr(mod_id, env, inner, pre, indent)
            ),
            UiExpr::Binary {
                op, left, right, ..
            } => {
                let l = self.emit_ref_expr(mod_id, env, left, pre, indent);
                let r = self.emit_ref_expr(mod_id, env, right, pre, indent);
                format!("({l} {} {r})", op.as_str())
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                let c = self.emit_ref_expr(mod_id, env, cond, pre, indent);
                let t = self.emit_ref_expr(mod_id, env, then_expr, pre, indent);
                let e = self.emit_ref_expr(mod_id, env, else_expr, pre, indent);
                format!("({c} ? {t} : {e})")
            }
            UiExpr::Call { callee, args, .. } => {
                if let Some(ResolvedSymbol::Intrinsic(ik)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    if ik == IntrinsicKind::Cx {
                        let mut parts = Vec::with_capacity(args.len());
                        for a in args {
                            if let UiCallArg::Expr(ae) = a {
                                parts.push(self.emit_ref_expr(mod_id, env, ae, pre, indent));
                            }
                        }
                        return format!("__ref_cx({})", parts.join(", "));
                    }
                    if matches!(
                        ik,
                        IntrinsicKind::Count
                            | IntrinsicKind::Sum
                            | IntrinsicKind::Min
                            | IntrinsicKind::Max
                    ) && let Some(UiCallArg::Expr(a0)) = args.first()
                    {
                        let u = self.uid();
                        let ats = self.emit_ref_expr(mod_id, env, a0, pre, indent);
                        let rv = format!("__rcmb_{u}");
                        let elem_acc = format!("{ats}[__i]");
                        let body_s = match args.get(1) {
                            Some(UiCallArg::Expr(ar)) => self.inline_ref_arrow_1(
                                mod_id,
                                env,
                                ar,
                                &elem_acc,
                                "__i",
                                &ModelType::Number,
                            ),
                            _ => if ik == IntrinsicKind::Count {
                                "true".to_owned()
                            } else {
                                elem_acc
                            },
                        };
                        let (init_v, step_v) = match ik {
                            IntrinsicKind::Count => ("0", format!("if ({body_s}) {rv}++;")),
                            IntrinsicKind::Sum => ("0", format!("{rv} += +({body_s});")),
                            IntrinsicKind::Min => (
                                "Infinity",
                                format!("const __v = +({body_s}); if (__v < {rv}) {rv} = __v;"),
                            ),
                            _ => (
                                "-Infinity",
                                format!("const __v = +({body_s}); if (__v > {rv}) {rv} = __v;"),
                            ),
                        };
                        pre.push_str(&format!(
                            "{pad}let {rv} = {init_v};\n{pad}for (let __i = 0; __i < {ats}.length; __i++) {{ {step_v} }}\n"
                        ));
                        return rv;
                    }
                    if ik == IntrinsicKind::Encode
                        && let Some(UiCallArg::Expr(a0)) = args.first()
                    {
                        let ats = self.emit_ref_expr(mod_id, env, a0, pre, indent);
                        if let Some((_, ty)) = self.extract_ref_chain_and_type(env, a0) {
                            return crate::engine::compiler::ui::model::inline_encode_expr(
                                &ats,
                                &ty,
                                &self.layout.structs,
                            );
                        }
                    }
                }
                if let UiExpr::Member {
                    object: arr_o,
                    prop: mname,
                    optional: false,
                    ..
                } = callee.peel_parens()
                    && matches!(
                        mname.as_str(),
                        "some" | "every" | "includes" | "indexOf" | "find" | "findIndex" | "reduce"
                    )
                {
                    let u = self.uid();
                    let ats = self.emit_ref_expr(mod_id, env, arr_o, pre, indent);
                    let rv = format!("__ram_{u}");
                    let elem_acc = format!("{ats}[__i]");
                    let pred = args
                        .first()
                        .and_then(|a| match a {
                            UiCallArg::Expr(e) => Some(self.inline_ref_arrow_1(
                                mod_id,
                                env,
                                e,
                                &elem_acc,
                                "__i",
                                &ModelType::Number,
                            )),
                            UiCallArg::Spread(_, _) => None,
                        })
                        .unwrap_or_else(|| "false".to_owned());
                    match mname.as_str() {
                        "some" => pre.push_str(&format!(
                            "{pad}let {rv} = false; for (let __i = 0; __i < {ats}.length; __i++) {{ if ({pred}) {{ {rv} = true; break; }} }}\n"
                        )),
                        "every" => pre.push_str(&format!(
                            "{pad}let {rv} = true; for (let __i = 0; __i < {ats}.length; __i++) {{ if (!({pred})) {{ {rv} = false; break; }} }}\n"
                        )),
                        "includes" => {
                            let nd = args
                                .first()
                                .and_then(|a| match a {
                                    UiCallArg::Expr(e) => {
                                        Some(self.emit_ref_expr(mod_id, env, e, pre, indent))
                                    }
                                    UiCallArg::Spread(_, _) => None,
                                })
                                .unwrap_or_else(|| "undefined".to_owned());
                            pre.push_str(&format!(
                                "{pad}let {rv} = false; {{ const __n = {nd}; for (let __i = 0; __i < {ats}.length; __i++) if ({ats}[__i] === __n) {{ {rv} = true; break; }} }}\n"
                            ));
                        }
                        "indexOf" => {
                            let nd = args
                                .first()
                                .and_then(|a| match a {
                                    UiCallArg::Expr(e) => {
                                        Some(self.emit_ref_expr(mod_id, env, e, pre, indent))
                                    }
                                    UiCallArg::Spread(_, _) => None,
                                })
                                .unwrap_or_else(|| "undefined".to_owned());
                            pre.push_str(&format!(
                                "{pad}let {rv} = -1; {{ const __n = {nd}; for (let __i = 0; __i < {ats}.length; __i++) if ({ats}[__i] === __n) {{ {rv} = __i; break; }} }}\n"
                            ));
                        }
                        "findIndex" => pre.push_str(&format!(
                            "{pad}let {rv} = -1; for (let __i = 0; __i < {ats}.length; __i++) {{ if ({pred}) {{ {rv} = __i; break; }} }}\n"
                        )),
                        "find" => {
                            pre.push_str(&format!(
                                "{pad}let {rv} = -1; for (let __i = 0; __i < {ats}.length; __i++) {{ if ({pred}) {{ {rv} = __i; break; }} }}\n"
                            ));
                            return format!("({rv} >= 0 ? {ats}[{rv}] : null)");
                        }
                        "reduce" => {
                            let init_s = args
                                .get(1)
                                .and_then(|a| match a {
                                    UiCallArg::Expr(e) => {
                                        Some(self.emit_ref_expr(mod_id, env, e, pre, indent))
                                    }
                                    UiCallArg::Spread(_, _) => None,
                                })
                                .unwrap_or_else(|| "0".to_owned());
                            let st = args
                                .first()
                                .and_then(|a| match a {
                                    UiCallArg::Expr(e) => {
                                        Some(self.inline_ref_reduce(mod_id, env, e, &rv, &elem_acc))
                                    }
                                    UiCallArg::Spread(_, _) => None,
                                })
                                .unwrap_or_else(|| rv.clone());
                            pre.push_str(&format!(
                                "{pad}let {rv} = {init_s}; for (let __i = 0; __i < {ats}.length; __i++) {{ {rv} = {st}; }}\n"
                            ));
                        }
                        _ => {}
                    }
                    return rv;
                }
                let cs = self.emit_ref_expr(mod_id, env, callee, pre, indent);
                let as_: Vec<String> = args
                    .iter()
                    .filter_map(|a| match a {
                        UiCallArg::Expr(e) => Some(self.emit_ref_expr(mod_id, env, e, pre, indent)),
                        UiCallArg::Spread(_, _) => None,
                    })
                    .collect();
                format!("{cs}({})", as_.join(", "))
            }
            _ => "0".to_owned(),
        }
    }

    fn inline_ref_arrow_1(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, RefBinding>,
        arrow: &UiExpr,
        p0_ts: &str,
        p1_ts: &str,
        elem_ty: &ModelType,
    ) -> String {
        let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
            return "false".to_owned();
        };
        let mut senv = env.clone();
        if let Some(p0) = params.first().and_then(UiParam::ident_name) {
            senv.insert(
                p0.to_owned(),
                RefBinding::RootSlice {
                    expr_ts: p0_ts.to_owned(),
                    chain: Vec::new(),
                    ty: elem_ty.clone(),
                },
            );
        }
        if let Some(p1) = params.get(1).and_then(UiParam::ident_name) {
            senv.insert(
                p1.to_owned(),
                RefBinding::Scalar {
                    expr_ts: p1_ts.to_owned(),
                    is_string: false,
                },
            );
        }
        let mut dp = String::new();
        match body {
            UiArrowBody::Expr(e) => self.emit_ref_expr(mod_id, &senv, e, &mut dp, 0),
            UiArrowBody::Block(bs) => bs
                .iter()
                .find_map(|s| match s {
                    UiStmt::Return(Some(e), _) => {
                        Some(self.emit_ref_expr(mod_id, &senv, e, &mut dp, 0))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| "false".to_owned()),
        }
    }

    fn inline_ref_arrow_2(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, RefBinding>,
        arrow: &UiExpr,
        a_ts: &str,
        b_ts: &str,
        elem_ty: &ModelType,
    ) -> String {
        let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
            return "0".to_owned();
        };
        let mut senv = env.clone();
        if let Some(p0) = params.first().and_then(UiParam::ident_name) {
            senv.insert(
                p0.to_owned(),
                RefBinding::RootSlice {
                    expr_ts: a_ts.to_owned(),
                    chain: Vec::new(),
                    ty: elem_ty.clone(),
                },
            );
        }
        if let Some(p1) = params.get(1).and_then(UiParam::ident_name) {
            senv.insert(
                p1.to_owned(),
                RefBinding::RootSlice {
                    expr_ts: b_ts.to_owned(),
                    chain: Vec::new(),
                    ty: elem_ty.clone(),
                },
            );
        }
        let mut dp = String::new();
        match body {
            UiArrowBody::Expr(e) => self.emit_ref_expr(mod_id, &senv, e, &mut dp, 0),
            UiArrowBody::Block(bs) => bs
                .iter()
                .find_map(|s| match s {
                    UiStmt::Return(Some(e), _) => {
                        Some(self.emit_ref_expr(mod_id, &senv, e, &mut dp, 0))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| "0".to_owned()),
        }
    }

    fn inline_ref_reduce(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, RefBinding>,
        arrow: &UiExpr,
        acc_ts: &str,
        el_ts: &str,
    ) -> String {
        let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
            return acc_ts.to_owned();
        };
        let mut senv = env.clone();
        if let Some(p0) = params.first().and_then(UiParam::ident_name) {
            senv.insert(
                p0.to_owned(),
                RefBinding::Scalar {
                    expr_ts: acc_ts.to_owned(),
                    is_string: false,
                },
            );
        }
        if let Some(p1) = params.get(1).and_then(UiParam::ident_name) {
            senv.insert(
                p1.to_owned(),
                RefBinding::Scalar {
                    expr_ts: el_ts.to_owned(),
                    is_string: false,
                },
            );
        }
        let mut dp = String::new();
        match body {
            UiArrowBody::Expr(e) => self.emit_ref_expr(mod_id, &senv, e, &mut dp, 0),
            UiArrowBody::Block(bs) => bs
                .iter()
                .find_map(|s| match s {
                    UiStmt::Return(Some(e), _) => {
                        Some(self.emit_ref_expr(mod_id, &senv, e, &mut dp, 0))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| acc_ts.to_owned()),
        }
    }

    fn try_ref_slice(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, RefBinding>,
        expr: &UiExpr,
    ) -> Option<RefBinding> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => match env.get(n)? {
                b @ (RefBinding::RootSlice { .. }
                | RefBinding::RowSlice { .. }
                | RefBinding::Handler { .. }
                | RefBinding::Slot { .. }) => Some(b.clone()),
                _ => None,
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(RefBinding::Props(pm)) = env.get(on)
                {
                    return pm.get(prop).cloned();
                }
                if let RefBinding::RootSlice {
                    expr_ts,
                    mut chain,
                    ty,
                } = self.try_ref_slice(mod_id, env, object)?
                {
                    let fty = self.layout.resolve_single_field(&ty, prop)?;
                    if fty.is_non_scalar_heap() {
                        chain.push(prop.clone());
                        return Some(RefBinding::RootSlice {
                            expr_ts: format!("{expr_ts}.{prop}"),
                            chain,
                            ty: fty,
                        });
                    }
                }
                None
            }
            UiExpr::Index {
                object,
                index,
                optional: false,
                ..
            } => {
                if let RefBinding::RootSlice {
                    expr_ts,
                    chain,
                    ty: ModelType::Array(elem),
                } = self.try_ref_slice(mod_id, env, object)?
                    && elem.is_non_scalar_heap()
                {
                    let mut pre = String::new();
                    let idx_ts = self.emit_ref_expr(mod_id, env, index, &mut pre, 0);
                    if pre.is_empty() {
                        return Some(RefBinding::RootSlice {
                            expr_ts: format!("{expr_ts}[{idx_ts}]"),
                            chain,
                            ty: *elem,
                        });
                    }
                }
                None
            }
            UiExpr::Call { callee, args, .. } => {
                if let Some(ResolvedSymbol::Helper(hid)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    let hname = self.prog.helpers[hid].local_name.clone();
                    if matches!(hname.as_str(), "top" | "currentTab")
                        && let Some(UiCallArg::Expr(a0)) = args.first()
                        && let Some(RefBinding::RootSlice {
                            expr_ts,
                            mut chain,
                            ty,
                        }) = self.try_ref_slice(mod_id, env, a0)
                    {
                        let field = if hname == "top" { "stack" } else { "items" };
                        if let Some(ModelType::Array(el)) =
                            self.layout.resolve_single_field(&ty, field)
                        {
                            chain.push(field.to_owned());
                            let ts = if hname == "top" {
                                format!("{expr_ts}.stack[{expr_ts}.stack.length - 1]")
                            } else {
                                format!("{expr_ts}.items[{expr_ts}.active]")
                            };
                            return Some(RefBinding::RootSlice {
                                expr_ts: ts,
                                chain,
                                ty: *el,
                            });
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    #[allow(clippy::type_complexity)]
    fn try_ref_slot(
        &self,
        env: &BTreeMap<String, RefBinding>,
        expr: &UiExpr,
    ) -> Option<(
        ModuleId,
        BTreeMap<String, RefBinding>,
        Vec<UiJsxChild>,
        Option<(Vec<UiParam>, UiArrowBody)>,
    )> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => match env.get(n)? {
                RefBinding::Slot {
                    mod_id,
                    env,
                    children,
                    render_arrow,
                } => Some((*mod_id, env.clone(), children.clone(), render_arrow.clone())),
                _ => None,
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(RefBinding::Props(pm)) = env.get(on)
                    && let Some(RefBinding::Slot {
                        mod_id,
                        env,
                        children,
                        render_arrow,
                    }) = pm.get(prop)
                {
                    return Some((*mod_id, env.clone(), children.clone(), render_arrow.clone()));
                }
                None
            }
            _ => None,
        }
    }

    fn extract_ref_chain_and_type(
        &self,
        env: &BTreeMap<String, RefBinding>,
        expr: &UiExpr,
    ) -> Option<(Vec<String>, ModelType)> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => match env.get(n)? {
                RefBinding::RootSlice { chain, ty, .. } => Some((chain.clone(), ty.clone())),
                _ => None,
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(RefBinding::Props(pm)) = env.get(on)
                    && let Some(RefBinding::RootSlice { chain, ty, .. }) = pm.get(prop)
                {
                    return Some((chain.clone(), ty.clone()));
                }
                let (mut bc, bt) = self.extract_ref_chain_and_type(env, object)?;
                let ft = self.layout.resolve_single_field(&bt, prop)?;
                bc.push(prop.clone());
                Some((bc, ft))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
enum RefHandlerCap {
    Ev(&'static str),
    StaticLens(u16),
    Row {
        lid: u16,
        hs: usize,
        rkn: Option<usize>,
        rks: Option<usize>,
        fcaps: BTreeMap<String, (usize, bool)>,
    },
    CNum(usize),
    CStr(usize),
    Local(usize, BTreeMap<String, RefLocalKind>),
    HProp(usize, usize),
    Props(BTreeMap<String, RefHandlerCap>),
}

fn is_missing_ref_prop(env: &BTreeMap<String, RefBinding>, expr: &UiExpr) -> bool {
    if let UiExpr::Member {
        object,
        prop,
        optional: false,
        ..
    } = expr.peel_parens()
        && let UiExpr::Ident(on, _) = object.peel_parens()
        && let Some(RefBinding::Props(pm)) = env.get(on)
    {
        return !pm.contains_key(prop);
    }
    false
}

fn scan_ref_local_idents(ts: &str, out: &mut BTreeSet<String>) {
    let bytes = ts.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let id = &ts[start..i];
            if id.starts_with("__rl_")
                || id.starts_with("__rfidx_")
                || id.starts_with("__rp_")
                || id.starts_with("__rh_")
                || id.starts_with("__rc_")
                || id.starts_with("__rcpar_")
                || id.starts_with("__rcpath_")
                || id.starts_with("__rf_raw_")
                || id.starts_with("__rf_vi_")
                || id.starts_with("__ri_v_")
                || id.starts_with("__ri_i_")
                || id.starts_with("__rvl_")
                || id.starts_with("__rel_")
            {
                out.insert(id.to_owned());
            }
        } else {
            i += 1;
        }
    }
}

fn collect_ref_env_locals(env: &BTreeMap<String, RefBinding>, out: &mut BTreeSet<String>) -> bool {
    for rb in env.values() {
        match rb {
            RefBinding::RootSlice { expr_ts, .. } | RefBinding::Scalar { expr_ts, .. } => {
                scan_ref_local_idents(expr_ts, out);
            }
            RefBinding::RowSlice {
                item_ts, idx_ts, ..
            } => {
                scan_ref_local_idents(item_ts, out);
                scan_ref_local_idents(idx_ts, out);
            }
            RefBinding::FoundRow {
                arr_ts, idx_var, ..
            } => {
                scan_ref_local_idents(arr_ts, out);
                scan_ref_local_idents(idx_var, out);
            }
            RefBinding::LocalPath { path_expr, .. } => {
                scan_ref_local_idents(path_expr, out);
            }
            RefBinding::Handler { hid_ts, cinst_ts } => {
                scan_ref_local_idents(hid_ts, out);
                scan_ref_local_idents(cinst_ts, out);
            }
            RefBinding::Slot { env: senv, .. } => {
                if !collect_ref_env_locals(senv, out) {
                    return false;
                }
            }
            RefBinding::Props(pm) => {
                if !collect_ref_env_locals(pm, out) {
                    return false;
                }
            }
        }
    }
    true
}

fn ref_code_mentions_ident(code: &str, target: &str) -> bool {
    let bytes = code.as_bytes();
    let tlen = target.len();
    if tlen == 0 || bytes.len() < tlen {
        return false;
    }
    let is_id_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let mut pos = 0;
    while let Some(rel) = code[pos..].find(target) {
        let idx = pos + rel;
        let before_ok = idx == 0 || !is_id_char(bytes[idx - 1]);
        let after_ok = idx + tlen == bytes.len() || !is_id_char(bytes[idx + tlen]);
        if before_ok && after_ok {
            return true;
        }
        pos = idx + tlen;
    }
    false
}

fn collect_ref_hoisted_locals(
    env: &BTreeMap<String, RefBinding>,
    code: &str,
) -> Option<Vec<String>> {
    let mut candidates = BTreeSet::new();
    if !collect_ref_env_locals(env, &mut candidates) {
        return None;
    }
    Some(
        candidates
            .into_iter()
            .filter(|id| {
                ref_code_mentions_ident(code, id)
                    && !code.contains(&format!("const {id} ="))
                    && !code.contains(&format!("let {id} ="))
            })
            .collect(),
    )
}

fn resolve_ref_hprop(
    callee: &UiExpr,
    henv: &BTreeMap<String, RefHandlerCap>,
) -> Option<(usize, usize)> {
    match callee.peel_parens() {
        UiExpr::Ident(n, _) => match henv.get(n)? {
            RefHandlerCap::HProp(h, c) => Some((*h, *c)),
            _ => None,
        },
        UiExpr::Member {
            object,
            prop,
            optional: false,
            ..
        } => {
            if let UiExpr::Ident(on, _) = object.peel_parens()
                && let Some(RefHandlerCap::Props(pm)) = henv.get(on)
                && let Some(RefHandlerCap::HProp(h, c)) = pm.get(prop)
            {
                return Some((*h, *c));
            }
            None
        }
        _ => None,
    }
}

fn extract_ref_key_field(
    layout: &ModelLayout,
    elem_ty: &ModelType,
    key_e: &Option<UiExpr>,
) -> Option<(String, bool)> {
    let arrow = key_e.as_ref()?;
    let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
        return None;
    };
    let p0 = params.first()?.ident_name()?;
    let be = match body {
        UiArrowBody::Expr(e) => e.peel_parens(),
        UiArrowBody::Block(bs) => bs.iter().find_map(|s| match s {
            UiStmt::Return(Some(e), _) => Some(e.peel_parens()),
            _ => None,
        })?,
    };
    if let UiExpr::Member {
        object,
        prop,
        optional: false,
        ..
    } = be
        && matches!(object.peel_parens(), UiExpr::Ident(n, _) if n == p0)
        && let Some(fty) = layout.resolve_single_field(elem_ty, prop)
    {
        match fty {
            ModelType::Number => return Some((prop.clone(), false)),
            ModelType::String | ModelType::StringEnum(_) => return Some((prop.clone(), true)),
            _ => {}
        }
    }
    None
}

// ============================================================================
// Deterministic Random UI Application & Interaction Tape Generator (Layer 3)
// ============================================================================

/// One scripted frame interaction step in a generated differential test case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RandomUiStep {
    /// Press the node whose `debugName` equals this string.
    PressDebugName(String),
    /// Press the `i`-th mounted row button (`debugName = "row-toggle-<i>"`, falling back to `"btn-inc"` if out of range).
    PressRowSlot(usize),
    /// Advance `n` ticks without input.
    AdvanceTicks(u32),
}

/// Complete deterministic generated `.tsx` application and interaction tape for a seed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RandomUiCase {
    pub seed: u64,
    pub source_tsx: String,
    pub steps: Vec<RandomUiStep>,
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }
}

/// Generate a deterministic valid Perceus-UI `.tsx` program and multi-frame input tape
/// exercising structs, nested slices, keyed `<For>`, `<Show>`, `<Switch>`, child components,
/// derived `count`/`sum` combinators, conditional Tailwind `cx(...)`, dynamic `style={{ ... }}`,
/// row-level transactions (O(1) dirty-row patches), appends, removals, and list reorders.
#[must_use]
pub fn generate_random_ui_case(seed: u64) -> RandomUiCase {
    let mut rng = SplitMix64::new(seed);
    let init_count = (rng.range(20) as i32) - 5;
    let modes = ["\"alpha\"", "\"beta\"", "\"gamma\""];
    let init_mode = modes[rng.range(modes.len())];
    let init_flag = rng.next_bool();
    let init_level = (rng.range(10) + 1) as i32;
    let n_items = rng.range(4) + 1;
    let use_filter_where = rng.next_bool();
    let use_child_badge = rng.next_bool();

    let mut items_lit = Vec::with_capacity(n_items);
    for i in 0..n_items {
        let id = (i + 1) as i32;
        let active = rng.next_bool();
        let score = (rng.range(30) as i32) + 1;
        items_lit.push(format!(
            "{{ id: {id}, label: \"item-{id}\", active: {active}, score: {score} }}"
        ));
    }
    let next_id = (n_items + 1) as i32;
    let step_delta = (rng.range(4) + 1) as i32;

    let where_attr = if use_filter_where {
        " where={(it) => it.score >= 0}"
    } else {
        ""
    };

    let badge_decl = if use_child_badge {
        "function Badge(props: { label: string; n: number; onBump: () => void }) {\n  return (\n    <View class=\"flex flex-row items-center gap-1 p-1 rounded bg-slate-800\" debugName=\"btn-badge\" onPress={props.onBump}>\n      <Text class=\"text-xs text-white\">{`${props.label}:${props.n}`}</Text>\n    </View>\n  );\n}\n"
    } else {
        ""
    };

    let badge_use = if use_child_badge {
        "<Badge label={m.title} n={m.sub.level} onBump={() => flipSub(m.sub)} />"
    } else {
        "<Text class=\"text-sm text-slate-200\">{`${m.title}:${m.sub.level}`}</Text>"
    };

    let source_tsx = format!(
        r#"import {{
  defineApp, tx, cx, count, sum,
  View, Text, Show, Switch, Match, For,
  type Draft, type Focus
}} from "perceus-ui";

interface Item {{
  id: number;
  label: string;
  active: boolean;
  score: number;
}}

interface SubState {{
  flag: boolean;
  level: number;
}}

interface Model {{
  count: number;
  title: string;
  mode: "alpha" | "beta" | "gamma";
  sub: SubState;
  items: Item[];
  nextId: number;
}}

function init(): Model {{
  return {{
    count: {init_count},
    title: "seed-{seed}",
    mode: {init_mode},
    sub: {{ flag: {init_flag}, level: {init_level} }},
    items: [{items}],
    nextId: {next_id},
  }};
}}

const inc = tx((d: Draft<Model>, delta: number) => {{
  d.count = d.count + delta;
}});

const cycleMode = tx((d: Draft<Model>) => {{
  if (d.mode === "alpha") {{
    d.mode = "beta";
  }} else if (d.mode === "beta") {{
    d.mode = "gamma";
  }} else {{
    d.mode = "alpha";
  }}
}});

const flipSub = tx((s: Draft<SubState>) => {{
  s.flag = !s.flag;
  s.level = s.level + 1;
}});

const toggleItem = tx((it: Draft<Item>) => {{
  it.active = !it.active;
  it.score = it.score + {step_delta};
}});

const addItem = tx((d: Draft<Model>) => {{
  const nid = d.nextId;
  d.items.push({{ id: nid, label: "added-" + nid, active: (nid % 2) === 0, score: nid * 3 }});
  d.nextId = nid + 1;
}});

const pruneFirstInactive = tx((d: Draft<Model>) => {{
  for (let i = 0; i < d.items.length; i++) {{
    if (!d.items[i].active) {{
      d.items.splice(i, 1);
      return;
    }}
  }}
  if (d.items.length > 0) {{
    d.items.pop();
  }}
}});

const reorderItems = tx((d: Draft<Model>) => {{
  d.items.reverse();
}});

{badge_decl}
function ItemRow(props: {{ item: Focus<Item>; rank: number; onRemoveAll: () => void }}) {{
  return (
    <View
      debugName="row-item"
      class={{cx("flex flex-row items-center justify-between p-2 rounded", props.item.active ? "bg-emerald-700" : "bg-slate-700")}}
      style={{{{ opacity: props.item.active ? 100 : 75, translateX: props.rank * 2 }}}}
      onPress={{() => toggleItem(props.item)}}
    >
      <Text class="text-sm font-medium text-white">{{`${{props.item.label}}#${{props.item.score}}`}}</Text>
      <Show when={{props.item.active}} fallback={{<Text class="text-xs text-slate-300">idle</Text>}}>
        <Text class="text-xs font-bold text-white">on</Text>
      </Show>
    </View>
  );
}}

function AppView(m: Focus<Model>) {{
  const activeCnt = count(m.items, (it) => it.active);
  const totalScore = sum(m.items, (it) => it.score);
  return (
    <View class="flex flex-col p-4 gap-2 bg-slate-900">
      <View class="flex flex-row items-center justify-between">
        <Text class="text-lg font-bold text-white">{{`c=${{m.count}} a=${{activeCnt}} s=${{totalScore}}`}}</Text>
        {badge_use}
      </View>
      <View class="flex flex-row gap-2">
        <View class="p-2 rounded bg-blue-600" debugName="btn-inc" onPress={{() => inc(m, {step_delta})}}><Text>+</Text></View>
        <View class="p-2 rounded bg-indigo-600" debugName="btn-mode" onPress={{() => cycleMode(m)}}><Text>mode</Text></View>
        <View class="p-2 rounded bg-teal-600" debugName="btn-sub" onPress={{() => flipSub(m.sub)}}><Text>sub</Text></View>
        <View class="p-2 rounded bg-green-600" debugName="btn-add" onPress={{() => addItem(m)}}><Text>add</Text></View>
        <View class="p-2 rounded bg-red-600" debugName="btn-rem" onPress={{() => pruneFirstInactive(m)}}><Text>rem</Text></View>
        <View class="p-2 rounded bg-amber-600" debugName="btn-rev" onPress={{() => reorderItems(m)}}><Text>rev</Text></View>
      </View>
      <Switch>
        <Match when={{m.mode === "alpha"}}><Text class="text-xs text-cyan-300">ALPHA</Text></Match>
        <Match when={{m.mode === "beta"}}><View class="p-1 bg-purple-800"><Text class="text-xs text-white">BETA</Text></View></Match>
        <Match when={{m.mode === "gamma"}}><Text class="text-xs text-amber-300">GAMMA</Text></Match>
      </Switch>
      <Show when={{m.sub.flag}} fallback={{<Text class="text-xs text-slate-400">sub-off</Text>}}>
        <Text class="text-xs text-emerald-300">{{`sub-on-${{m.sub.level}}`}}</Text>
      </Show>
      <Show when={{m.items.length > 0}} fallback={{<Text class="text-sm text-slate-500">empty</Text>}}>
        <For each={{m.items}} key={{(it) => it.id}}{where_attr}>
          {{(item, idx) => <ItemRow item={{item}} rank={{idx}} onRemoveAll={{() => pruneFirstInactive(m)}} />}}
        </For>
      </Show>
    </View>
  );
}}

export default defineApp({{
  init,
  view: AppView,
}});
"#,
        items = items_lit.join(", ")
    );

    let button_names = [
        "btn-inc", "btn-mode", "btn-sub", "btn-add", "btn-rem", "btn-rev",
    ];
    let n_steps = rng.range(9) + 8;
    let mut steps = Vec::with_capacity(n_steps);
    for _ in 0..n_steps {
        let pick = rng.range(10);
        if pick < 6 {
            let b = button_names[rng.range(button_names.len())];
            steps.push(RandomUiStep::PressDebugName(b.to_owned()));
        } else if pick < 9 {
            steps.push(RandomUiStep::PressRowSlot(rng.range(5)));
        } else {
            steps.push(RandomUiStep::AdvanceTicks((rng.range(3) + 1) as u32));
        }
    }

    let _ = Span::default();
    RandomUiCase {
        seed,
        source_tsx,
        steps,
    }
}

fn resolve_ref_static_const_array(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    object: &UiExpr,
    env: &BTreeMap<String, RefBinding>,
    scalar_ast_by_ts: &BTreeMap<String, UiExpr>,
) -> Option<(
    String,
    Vec<crate::engine::compiler::ui::ast::UiArrayElem>,
)> {
    use crate::engine::compiler::ui::view::peel_const_table_expr;
    if let Some(ResolvedSymbol::Const(cid)) = prog.resolve_member_symbol(mod_id, object)
        && let UiExpr::Array(elems, _) = peel_const_table_expr(&prog.consts[cid].init)
    {
        return Some((prog.consts[cid].mangled_name.clone(), elems.clone()));
    }
    let expr_ts = match object.peel_parens() {
        UiExpr::Ident(n, _) => match env.get(n) {
            Some(RefBinding::Scalar { expr_ts, .. }) => Some(expr_ts.clone()),
            _ => None,
        },
        UiExpr::Member {
            object: obj, prop, ..
        } => {
            if let UiExpr::Ident(pn, _) = obj.peel_parens()
                && let Some(RefBinding::Props(pmap)) = env.get(pn)
            {
                match pmap.get(prop) {
                    Some(RefBinding::Scalar { expr_ts, .. }) => Some(expr_ts.clone()),
                    None => return Some(("[]".to_owned(), Vec::new())),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }?;
    let ast = scalar_ast_by_ts.get(&expr_ts)?;
    if let UiExpr::Array(elems, _) = peel_const_table_expr(ast) {
        return Some((expr_ts, elems.clone()));
    }
    if let UiExpr::Ident(cname, _) = peel_const_table_expr(ast) {
        for c in &prog.consts {
            if (c.local_name == *cname || c.mangled_name == *cname)
                && let UiExpr::Array(elems, _) = peel_const_table_expr(&c.init)
            {
                return Some((c.mangled_name.clone(), elems.clone()));
            }
        }
    }
    None
}
