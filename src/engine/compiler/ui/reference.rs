//! Shared `StyleCompiler::with_theme` program style builder (`Implementation §2.9`),
//! multi-module `FunctionTree` linker (`D9`, `D15`), true Reference Backend (`Implementation §2.11`),
//! and deterministic random Perceus-UI program & interaction tape generator
//! (`Quality & Tooling §1–2`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::{
    ClosureSource, ClosureVariable, ClosureVariableKind, ClosureVariableName, TsTypeHint,
};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::ir::{FunctionId, IrConstant, IrOp};
use crate::engine::compiler::ui::codegen::AssembledUiArtifact;
use crate::engine::compiler::ui::diag::{
    UiDiagnostic, UiFixEdit, UiSeverity, UiSpan, push_json_escaped,
};
use crate::engine::compiler::ui::dirty::DirtyAllocation;
use crate::engine::compiler::ui::emitter::{
    ModuleClosureTarget, ModuleIrLinker, PreparedLinkModule, compile_bundle_fn_to_oxc,
    ensure_ir_string_const, expand_jsx_to_runtime_calls_in_tree, lower_ui_module_tree_with_debug,
};
use crate::engine::compiler::ui::front_end::parse_and_resolve_ui_module_owned;
use crate::engine::compiler::ui::jsx::{FrontEndJsxAttr, FrontEndJsxAttrValue};
use crate::engine::compiler::ui::model::{ModelLayout, ModelType};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ModuleRole, ResolvedSymbol, closure_name_string,
    ir_const_string,
};
use crate::engine::compiler::ui::report::{
    DirtyClassReport, DirtyDomainReport, TxReportEntry, UiBuildReport,
};
use crate::engine::compiler::ui::style::{
    ClassSegment, STYLE_ID_NONE, StyleDiagnostic, StyleLocation, StyleNumberer,
    StyleTransitionSpec, StyleVocabulary, canonicalize_class_tokens, prop_anim_bit,
};
use crate::engine::compiler::ui::summary::ProgramSummaries;
use crate::engine::value::JsString;

// ============================================================================
// Shared Style Compilation (`StyleCompiler::with_theme`, `DCST` v2, `PUI501`–`PUI503`)
// ============================================================================

/// Dynamic input term feeding a pre-enumerated conditional `class` attribute (`Implementation §2.9`).
#[derive(Clone, Debug)]
pub enum CondClassInput {
    /// Boolean condition (`cond && "cls"` or `cond ? "a" : "b"`): `false -> 0`, `true -> 1`
    /// (for `cond && "cls"`) or `true -> 0`, `false -> 1` (for `cond ? "a" : "b"`).
    Bool {
        cond_range: Range<usize>,
        true_choice: usize,
        false_choice: usize,
    },
    /// Multi-arm nested ternary chain (`c0 ? "s0" : c1 ? "s1" : ... : "sK"`), yielding choice index `0..=K`.
    MultiBranch {
        cond_ranges: Vec<Range<usize>>,
        choice_count: usize,
    },
}

impl CondClassInput {
    #[must_use]
    pub fn radix(&self) -> usize {
        match self {
            Self::Bool { .. } => 2,
            Self::MultiBranch { choice_count, .. } => *choice_count,
        }
    }
}

/// Pre-compiled `class` attribute attached to a `FrontEndJsxNode`.
#[derive(Clone, Debug)]
pub enum CompiledClassAttr {
    /// Constant `DCST` `style_id` (`STYLE_ID_NONE = -1` for empty class string).
    Static(i32),
    /// Pre-enumerated Cartesian combination table (`<= 256` entries, `PUI502`-checked):
    /// `combo_index = sum_i (choice_i * stride_i) -> combo_style_ids[combo_index]`.
    Cartesian {
        owner_fn: FunctionId,
        inputs: Vec<CondClassInput>,
        combo_style_ids: Vec<i32>,
    },
    /// Dynamic runtime class expression (e.g. `props.class` or permissive dynamic string),
    /// resolved via `__pui_styleId(str)` or specialized when `props.class` is static at call site.
    DynamicExpr {
        owner_fn: FunctionId,
        expr_range: Range<usize>,
    },
}

/// Program-wide numbered class-name list (`styles.json`), node `class` map, and static image list (`D11`).
#[derive(Clone, Debug)]
pub struct ProgramStyles {
    pub styles_json: String,
    pub record_count: usize,
    /// Representative canonical class string per `style_id` `0..record_count` in exact `0..N` order.
    pub ordered_representatives: Vec<String>,
    /// Pre-parsed PocketJS transition parameters per `style_id` `0..record_count`.
    pub style_transitions: Vec<Option<StyleTransitionSpec>>,
    /// All canonical/raw class strings mapped to their integer `style_id` (`0..record_count`).
    pub style_map_entries: Vec<(String, i32)>,
    /// Pre-compiled `class` attribute per `(ModuleId, jsx_node_id)`.
    pub node_classes: BTreeMap<(ModuleId, usize), CompiledClassAttr>,
    /// Interned static `<Image src="...">` asset paths (`0..K`).
    pub image_paths: Vec<String>,
    pub image_ids: BTreeMap<String, i32>,
}

impl ProgramStyles {
    /// True if at least one numbered style entry defines an active transition (`dur_ms > 0`).
    #[must_use]
    pub fn has_active_transitions(&self) -> bool {
        self.style_transitions
            .iter()
            .any(|t| t.is_some_and(|s| s.dur_ms > 0))
    }

    /// Return `(dur_ms, easing, delay_ms)` when `style_id` actively transitions `prop_id` (`dur_ms > 0`).
    #[must_use]
    pub fn transition_for(&self, style_id: i32, prop_id: i32) -> Option<(u16, u8, u16)> {
        if style_id < 0 {
            return None;
        }
        let bit = prop_anim_bit(prop_id)?;
        let spec = (*self.style_transitions.get(style_id as usize)?)?;
        if spec.dur_ms == 0 || (spec.mask & (1u64 << bit)) == 0 {
            return None;
        }
        Some((spec.dur_ms, spec.easing, spec.delay_ms))
    }
}

fn style_location_of(prog: &LinkedProgram, mod_id: ModuleId, span: Span) -> StyleLocation {
    let sp = prog.span_of(mod_id, span);
    StyleLocation {
        file: sp.file,
        line: sp.start_line,
        column: sp.start_col,
        end_line: sp.end_line,
        end_column: sp.end_col,
    }
}

/// Number every static and conditional `class` attribute across the linked program (`D11`, `Implementation §2.9`).
///
/// When `style_vocabulary` is provided, checks class-name membership (`PUI503`); otherwise records
/// exact source positions in `styles.json` for PocketJS's tools to validate and translate.
pub(crate) fn compile_program_styles(
    prog: &mut LinkedProgram,
    strict_mode: bool,
    style_vocabulary: Option<&StyleVocabulary>,
) -> ProgramStyles {
    let mut compiler = StyleNumberer::with_vocabulary(style_vocabulary.cloned());

    let mut node_classes: BTreeMap<(ModuleId, usize), CompiledClassAttr> = BTreeMap::new();
    let mut extra_style_map: BTreeMap<String, i32> = BTreeMap::new();
    let mut image_paths: Vec<String> = Vec::new();
    let mut image_ids: BTreeMap<String, i32> = BTreeMap::new();

    let mod_count = prog.modules.len();
    // Pre-scan all static `class="..."` / `*Class="..."` attributes passed to non-host JSX components
    // (such as `<Button class="flex-1"/>` or `<Tabs tabClass="..."/>`) so `cx(..., props.class)`
    // inside `perceus-ui/kit` and `perceus-ui/nav` precompiles every reachable combination into `DCST`!
    let mut prop_class_candidates: Vec<String> = vec![String::new()];
    for mod_id in 0..mod_count {
        if !matches!(
            prog.modules[mod_id].role,
            ModuleRole::App | ModuleRole::Framework
        ) {
            continue;
        }
        for node in &prog.modules[mod_id].tree.jsx_views {
            if matches!(
                node.tag.as_deref().unwrap_or(""),
                "View"
                    | "Text"
                    | "Image"
                    | "TextInput"
                    | "Scroll"
                    | "Show"
                    | "Switch"
                    | "Match"
                    | "For"
                    | "Index"
                    | "Defer"
                    | "Portal"
                    | "ErrorBoundary"
                    | ""
            ) {
                continue;
            }
            for attr in &node.attributes {
                let FrontEndJsxAttr::Named { name, value, .. } = attr else {
                    continue;
                };
                if name != "class" && !name.ends_with("Class") {
                    continue;
                }
                match value {
                    FrontEndJsxAttrValue::String { value: lit, .. } => {
                        let trimmed = lit.trim().to_owned();
                        if !trimmed.is_empty() && !prop_class_candidates.contains(&trimmed) {
                            prop_class_candidates.push(trimmed);
                        }
                    }
                    FrontEndJsxAttrValue::Expr {
                        mark_expr_id: Some(eid),
                        ..
                    } => {
                        if let Some(er) = prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                            &prog.modules[mod_id].tree.functions[node.owner_function].ops,
                            *eid,
                        ) && let Some((seg, _)) =
                            classify_class_segment(prog, mod_id, node.owner_function, er)
                        {
                            let push_cand = |s: &str, out: &mut Vec<String>| {
                                let t = s.trim().to_owned();
                                if !t.is_empty() && !out.contains(&t) {
                                    out.push(t);
                                }
                            };
                            match seg {
                                ClassSegment::Static(s) | ClassSegment::Optional(s) => {
                                    push_cand(&s, &mut prop_class_candidates);
                                }
                                ClassSegment::Branches(bs) => {
                                    for s in bs {
                                        push_cand(&s, &mut prop_class_candidates);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    for mod_id in 0..mod_count {
        let role = prog.modules[mod_id].role;
        if !matches!(role, ModuleRole::App | ModuleRole::Framework) {
            continue;
        }
        // Only validate/compile JSX in `App` modules or reachable `Framework` `.tsx` components (`nav.tsx`, `kit.tsx`)
        let is_framework = role == ModuleRole::Framework;
        let jsx_count = prog.modules[mod_id].tree.jsx_views.len();
        if jsx_count == 0 {
            continue;
        }
        for jsx_idx in 0..jsx_count {
            let node = prog.modules[mod_id].tree.jsx_views[jsx_idx].clone();
            if is_framework {
                // Only compile JSX inside reachable framework components (`Stack`, `Tabs`, `Button`, etc.)
                // including inline render arrows (`<For>{(t) => ...}</For>`) nested inside them!
                let mut check_fn = Some(node.owner_function);
                let mut owner_reachable = false;
                for _ in 0..8 {
                    let Some(fid) = check_fn else {
                        break;
                    };
                    if prog.components.iter().any(|c| {
                        c.module_id == mod_id
                            && c.fn_id == fid
                            && prog.reachable_components.contains(&c.comp_id)
                    }) {
                        owner_reachable = true;
                        break;
                    }
                    // Walk up to parent function whose `constants` contains `IrConstant::Child(fid)`
                    check_fn = prog.modules[mod_id]
                        .tree
                        .functions
                        .iter()
                        .enumerate()
                        .find_map(|(pfid, pfn)| {
                            pfn.constants
                                .iter()
                                .any(|c| matches!(c, IrConstant::Child(cfid) if *cfid == fid))
                                .then_some(pfid)
                        });
                }
                if !owner_reachable {
                    continue;
                }
            }

            for attr in &node.attributes {
                let FrontEndJsxAttr::Named {
                    name,
                    value: attr_val,
                    span: attr_span,
                    ..
                } = attr
                else {
                    continue;
                };

                if name == "src"
                    && let FrontEndJsxAttrValue::String { value: src_str, .. } = attr_val
                    && !src_str.is_empty()
                    && !image_ids.contains_key(src_str)
                {
                    let id = image_paths.len() as i32;
                    image_paths.push(src_str.clone());
                    image_ids.insert(src_str.clone(), id);
                }

                if name == "style" {
                    let is_host_tag = matches!(
                        node.tag.as_deref().unwrap_or(""),
                        "View" | "Text" | "Image" | "Sprite" | "Surface" | "TextInput" | "Scroll"
                    );
                    validate_style_attr(
                        prog,
                        mod_id,
                        node.owner_function,
                        is_host_tag,
                        attr_val,
                        *attr_span,
                    );
                    continue;
                }

                if name != "class" {
                    continue;
                }

                match attr_val {
                    FrontEndJsxAttrValue::BoolShorthand | FrontEndJsxAttrValue::Jsx(_) => {
                        let sp = prog.span_of(mod_id, *attr_span);
                        prog.diagnostics.push(UiDiagnostic::for_code(
                            "PUI503",
                            strict_mode,
                            sp,
                            "`class` attribute must be a string literal, ternary, or `cx(...)` expression.",
                            "Pass a space-separated utility class string such as `class=\"flex flex-col p-2\"`.",
                        ));
                        node_classes
                            .insert((mod_id, jsx_idx), CompiledClassAttr::Static(STYLE_ID_NONE));
                    }
                    FrontEndJsxAttrValue::String {
                        value: lit,
                        span: lit_span,
                    } => {
                        let loc = style_location_of(prog, mod_id, *lit_span);
                        match compiler.number_class_literal(lit, Some(loc)) {
                            Ok(sid) => {
                                record_style_mapping(&mut extra_style_map, lit, sid);
                                node_classes
                                    .insert((mod_id, jsx_idx), CompiledClassAttr::Static(sid));
                            }
                            Err(sdiags) => {
                                for sd in sdiags {
                                    push_style_diagnostic(
                                        prog,
                                        mod_id,
                                        *lit_span,
                                        true,
                                        sd,
                                        strict_mode,
                                    );
                                }
                                node_classes.insert(
                                    (mod_id, jsx_idx),
                                    CompiledClassAttr::Static(STYLE_ID_NONE),
                                );
                            }
                        }
                    }
                    FrontEndJsxAttrValue::Expr {
                        mark_expr_id,
                        expr_span,
                        ..
                    } => {
                        let Some(eid) = *mark_expr_id else {
                            continue;
                        };
                        let Some(expr_range) =
                            prog.modules[mod_id].tree.ui_meta.locate_jsx_expr_ops(
                                &prog.modules[mod_id].tree.functions[node.owner_function].ops,
                                eid,
                            )
                        else {
                            continue;
                        };
                        let compiled_attr = compile_class_expr_slice(
                            prog,
                            mod_id,
                            node.owner_function,
                            expr_range,
                            *expr_span,
                            &prop_class_candidates,
                            &mut compiler,
                            &mut extra_style_map,
                            strict_mode,
                        );
                        node_classes.insert((mod_id, jsx_idx), compiled_attr);
                    }
                }
            }
        }
    }

    let finished = compiler.finish(&image_paths);
    let record_count = finished.entries.len();
    for (lit, &sid_u16) in &finished.ids {
        record_style_mapping(&mut extra_style_map, lit, i32::from(sid_u16));
    }

    let ordered_representatives: Vec<String> = finished
        .entries
        .iter()
        .map(|entry| entry.classes.clone())
        .collect();
    let style_transitions: Vec<Option<StyleTransitionSpec>> = finished
        .entries
        .iter()
        .map(|entry| entry.transition)
        .collect();

    let style_map_entries: Vec<(String, i32)> = extra_style_map.into_iter().collect();

    ProgramStyles {
        styles_json: finished.styles_json,
        record_count,
        ordered_representatives,
        style_transitions,
        style_map_entries,
        node_classes,
        image_paths,
        image_ids,
    }
}

fn record_style_mapping(map: &mut BTreeMap<String, i32>, raw_lit: &str, sid: i32) {
    if sid < 0 {
        return;
    }
    let canon = canonicalize_class_tokens(raw_lit);
    if !canon.is_empty() {
        map.insert(canon, sid);
    }
    let trimmed = raw_lit.trim();
    if !trimmed.is_empty() {
        map.insert(trimmed.to_owned(), sid);
    }
}

fn push_style_diagnostic(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    outer_span: Span,
    has_quotes: bool,
    sd: StyleDiagnostic,
    strict_mode: bool,
) {
    let raw = &prog.modules[mod_id].raw_source;
    let logical = &prog.modules[mod_id].logical_path;
    let base_off = if has_quotes {
        outer_span.start.byte_offset.saturating_add(1)
    } else {
        outer_span.start.byte_offset
    };
    let (s_byte, e_byte) =
        if sd.span.start < sd.span.end && base_off + sd.span.end <= outer_span.end.byte_offset {
            (base_off + sd.span.start, base_off + sd.span.end)
        } else {
            (outer_span.start.byte_offset, outer_span.end.byte_offset)
        };
    let ui_span = UiSpan::from_bytes(logical, raw, s_byte, e_byte);
    let suggestion_text = sd.suggestion.as_ref().map_or_else(
        || "Use supported PocketJS Tailwind utilities (`docs/perceus-ui/programming-model.md#13-styles`).".to_owned(),
        |sug| format!("Replace `{}` with `{sug}`.", sd.token),
    );
    let mut diag = UiDiagnostic::for_code(
        sd.code.as_str(),
        strict_mode,
        ui_span.clone(),
        sd.message,
        suggestion_text,
    );
    if let Some(edit) = sd.edit {
        let edit_span = UiSpan::from_bytes(
            logical,
            raw,
            base_off + edit.range.start,
            (base_off + edit.range.end).min(raw.len()),
        );
        diag = diag.with_fix(UiFixEdit {
            description: format!("Replace `{}` with `{}`", sd.token, edit.replacement),
            span: edit_span,
            replacement: edit.replacement,
        });
    }
    prog.diagnostics.push(diag);
}

fn unwrap_const_local_init_range(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    mut range: Range<usize>,
) -> Range<usize> {
    let func = &prog.modules[mod_id].tree.functions[owner_fn];
    let ops = &func.ops;
    for _ in 0..4 {
        let r = trim_noop_marks(prog, mod_id, owner_fn, range.clone());
        if r.len() != 1 {
            break;
        }
        let IrOp::Bytecode(Instruction::GetLocal(loc) | Instruction::GetLocalCheck(loc)) =
            ops[r.start].op
        else {
            break;
        };
        let is_const = func.bindings.iter().any(|b| {
            b.storage == crate::engine::compiler::model::bindings::BindingStorage::Local(loc)
                && matches!(
                    b.kind,
                    crate::engine::compiler::model::bindings::BindingKind::Lexical {
                        is_const: true
                    }
                )
        });
        if !is_const {
            break;
        }
        // Find the unique `InitializeLocal(loc) | PutLocal(loc)` in `ops[..r.start]`
        let mut init_put = None;
        let mut writes = 0usize;
        for (idx, sop) in ops.iter().enumerate() {
            if matches!(
                sop.op,
                IrOp::Bytecode(
                    Instruction::InitializeLocal(l)
                        | Instruction::PutLocal(l)
                        | Instruction::PutLocalCheck(l)
                        | Instruction::SetLocal(l)
                        | Instruction::SetLocalCheck(l)
                ) if l == loc
            ) {
                writes += 1;
                if idx < r.start {
                    init_put = Some(idx);
                }
            }
        }
        let Some(put_idx) = init_put.filter(|_| writes == 1) else {
            break;
        };
        // Find the statement boundary right before `put_idx` (an op with no live forward jump crossing past `idx + 1`),
        // then pick the longest self-contained 1-value expression slice `cand_start..put_idx`!
        let mut prev_stmt_end = 0usize;
        let mut furthest_jump = 0usize;
        for (idx, sop) in ops[..put_idx].iter().enumerate() {
            if let IrOp::Bytecode(
                Instruction::Goto(t)
                | Instruction::IfFalse(t)
                | Instruction::IfTrue(t)
                | Instruction::Catch(t),
            ) = sop.op
            {
                furthest_jump = furthest_jump.max(t as usize);
            }
            let is_stmt_end = matches!(
                sop.op,
                IrOp::ParameterInitializationEnd
                    | IrOp::Bytecode(
                        Instruction::InitializeLocal(_)
                            | Instruction::PutLocal(_)
                            | Instruction::PutLocalCheck(_)
                            | Instruction::Drop
                    )
            );
            if is_stmt_end && furthest_jump <= idx + 1 {
                prev_stmt_end = idx + 1;
            }
        }
        let mut found_init = None;
        for cand_start in prev_stmt_end..put_idx {
            if find_n_values_end_until(ops, cand_start, put_idx + 1, 1, |e| e == put_idx)
                == Some(put_idx)
            {
                found_init = Some(cand_start..put_idx);
                break;
            }
        }
        let Some(init_range) = found_init else {
            break;
        };
        range = init_range;
    }
    range
}

fn compile_class_expr_slice(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    raw_expr_range: Range<usize>,
    expr_span: Span,
    prop_class_candidates: &[String],
    compiler: &mut StyleNumberer,
    extra_style_map: &mut BTreeMap<String, i32>,
    strict_mode: bool,
) -> CompiledClassAttr {
    let expr_range = unwrap_const_local_init_range(prog, mod_id, owner_fn, raw_expr_range);
    let loc = style_location_of(prog, mod_id, expr_span);

    // 1. Single string literal `{ "flex p-2" }`
    if let Some(lit) = match_single_string_const(prog, mod_id, owner_fn, expr_range.clone()) {
        return match compiler.number_class_literal(&lit, Some(loc)) {
            Ok(sid) => {
                record_style_mapping(extra_style_map, &lit, sid);
                CompiledClassAttr::Static(sid)
            }
            Err(sdiags) => {
                for sd in sdiags {
                    push_style_diagnostic(prog, mod_id, expr_span, false, sd, strict_mode);
                }
                CompiledClassAttr::Static(STYLE_ID_NONE)
            }
        };
    }

    // 2. `cx(seg0, seg1, ...)` call
    if let Some(arg_ranges) = match_cx_call_args(prog, mod_id, owner_fn, expr_range.clone()) {
        let mut segments = Vec::with_capacity(arg_ranges.len());
        let mut inputs = Vec::new();
        let mut all_enumerable = true;

        for ar in arg_ranges {
            match classify_class_segment(prog, mod_id, owner_fn, ar) {
                Some((seg, Some(inp))) => {
                    segments.push(seg);
                    inputs.push(inp);
                }
                Some((seg, None)) => {
                    segments.push(seg);
                }
                None => {
                    all_enumerable = false;
                    break;
                }
            }
        }

        if all_enumerable {
            return match compiler.enumerate_conditional_segments(&segments, Some(loc)) {
                Ok(combos) => {
                    let mut ids = Vec::with_capacity(combos.len());
                    for c in combos {
                        record_style_mapping(extra_style_map, &c.combined_literal, c.style_id);
                        ids.push(c.style_id);
                    }
                    if inputs.is_empty() {
                        CompiledClassAttr::Static(ids.first().copied().unwrap_or(STYLE_ID_NONE))
                    } else {
                        CompiledClassAttr::Cartesian {
                            owner_fn,
                            inputs,
                            combo_style_ids: ids,
                        }
                    }
                }
                Err(sdiags) => {
                    for sd in sdiags {
                        push_style_diagnostic(prog, mod_id, expr_span, false, sd, strict_mode);
                    }
                    CompiledClassAttr::Static(STYLE_ID_NONE)
                }
            };
        }
    }

    // 3. Standalone ternary or logical-AND (`cond ? "a" : "b"` or `cond && "a"`)
    if let Some((seg, inp_opt)) = classify_class_segment(prog, mod_id, owner_fn, expr_range.clone())
    {
        return match compiler.enumerate_conditional_segments(&[seg], Some(loc)) {
            Ok(combos) => {
                let mut ids = Vec::with_capacity(combos.len());
                for c in combos {
                    record_style_mapping(extra_style_map, &c.combined_literal, c.style_id);
                    ids.push(c.style_id);
                }
                if let Some(inp) = inp_opt {
                    CompiledClassAttr::Cartesian {
                        owner_fn,
                        inputs: vec![inp],
                        combo_style_ids: ids,
                    }
                } else {
                    CompiledClassAttr::Static(ids.first().copied().unwrap_or(STYLE_ID_NONE))
                }
            }
            Err(sdiags) => {
                for sd in sdiags {
                    push_style_diagnostic(prog, mod_id, expr_span, false, sd, strict_mode);
                }
                CompiledClassAttr::Static(STYLE_ID_NONE)
            }
        };
    }

    // 4. Statically enumerable untagged template literal or `+` string concatenation
    // (e.g. `` class={`flex items-center ${active ? "bg-cyan-500" : "bg-slate-800"}`} ``
    // or `` class={`bg-${ok ? "emerald" : "red"}-600`} ``).
    if let Some(compiled_tpl) = compile_enumerable_template_class_expr(
        prog,
        mod_id,
        owner_fn,
        expr_range.clone(),
        expr_span,
        loc.clone(),
        compiler,
        extra_style_map,
        strict_mode,
    ) {
        return compiled_tpl;
    }

    // Pre-number any static string literal fallbacks and `cx(...)` combinations inside dynamic
    // prop-forwarded class expressions (e.g. `Button`, `Badge`, `Card`, `Stack`, `Tabs`).
    precompile_string_literals_in_slice(
        prog,
        mod_id,
        owner_fn,
        expr_range.clone(),
        prop_class_candidates,
        Some(loc),
        compiler,
        extra_style_map,
    );

    if !is_allowed_prop_class_forward(prog, mod_id, owner_fn, expr_range.clone()) {
        let ui_span = prog.span_of(mod_id, expr_span);
        // Hard compile error in BOTH permissive and strict modes: unenumerable `class={...}`
        // cannot be entered into `styles.json` and would otherwise silently drop at runtime (`-1`).
        prog.diagnostics.push(UiDiagnostic::error(
            "PUI502",
            ui_span,
            "Dynamic `class={...}` expression cannot be statically enumerated into a finite set of style IDs.".to_owned(),
            "Use string literals, ternary branches (`cond ? \"a\" : \"b\"`), `cx(\"base\", cond && \"active\")`, or a template literal whose interpolations are string ternaries; use `style={{ ... }}` for numeric runtime properties.".to_owned(),
        ));
    }

    CompiledClassAttr::DynamicExpr {
        owner_fn,
        expr_range,
    }
}

/// Validate `style={...}` attributes at compile time so unknown PocketJS property keys
/// (e.g. typos or unsupported CSS names) and unsupported non-object `style` expressions
/// produce a hard `PUI504` compile error instead of being silently dropped.
fn validate_style_attr(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    is_host_tag: bool,
    attr_val: &FrontEndJsxAttrValue,
    attr_span: Span,
) {
    match attr_val {
        FrontEndJsxAttrValue::BoolShorthand
        | FrontEndJsxAttrValue::String { .. }
        | FrontEndJsxAttrValue::Jsx(_) => {
            if is_host_tag {
                let sp = prog.span_of(mod_id, attr_span);
                prog.diagnostics.push(UiDiagnostic::error(
                    "PUI504",
                    sp,
                    "`style` attribute on a host element must be an inline object literal `style={{ ... }}`.",
                    "Pass PocketJS style properties as an object literal, e.g. `style={{ opacity: 0.8, rotate: angle, originX: 0 }}`.",
                ));
            }
        }
        FrontEndJsxAttrValue::Expr {
            mark_expr_id,
            expr_span,
            ..
        } => {
            let Some(eid) = *mark_expr_id else {
                return;
            };
            let Some(raw) = prog.modules[mod_id]
                .tree
                .ui_meta
                .locate_jsx_expr_ops(&prog.modules[mod_id].tree.functions[owner_fn].ops, eid)
            else {
                return;
            };
            let r = trim_noop_marks(
                prog,
                mod_id,
                owner_fn,
                unwrap_const_local_init_range(prog, mod_id, owner_fn, raw),
            );
            if r.is_empty() {
                return;
            }
            let func = &prog.modules[mod_id].tree.functions[owner_fn];
            let ops = &func.ops;

            // Allow explicit `undefined` / `null`
            if r.len() == 1
                && matches!(
                    ops[r.start].op,
                    IrOp::Bytecode(Instruction::Undefined | Instruction::Null)
                )
            {
                return;
            }

            if matches!(ops[r.start].op, IrOp::Bytecode(Instruction::Object)) {
                let mut p = r.start + 1;
                let mut bad_keys: Vec<(String, Span)> = Vec::new();
                let mut malformed_object = false;
                while p < r.end {
                    let Some(ve) = find_n_values_end_until(ops, p, r.end, 1, |ve| {
                        ve < r.end
                            && matches!(ops[ve].op, IrOp::Bytecode(Instruction::DefineField(_)))
                    }) else {
                        malformed_object = true;
                        break;
                    };
                    if let IrOp::Bytecode(Instruction::DefineField(kc)) = ops[ve].op
                        && let Some(kname) = ir_const_string(func, kc)
                    {
                        if oxide_core::ui_host::host_style_prop_id(&kname).is_none() {
                            bad_keys.push((kname, *expr_span));
                        }
                        p = ve + 1;
                    } else {
                        malformed_object = true;
                        break;
                    }
                }
                if malformed_object && is_host_tag {
                    let sp = prog.span_of(mod_id, *expr_span);
                    prog.diagnostics.push(UiDiagnostic::error(
                        "PUI504",
                        sp,
                        "`style={{ ... }}` must contain only statically named PocketJS property entries (no spreads or computed keys).",
                        "List each dynamic property directly in the object literal, e.g. `style={{ translateX: x, opacity: a }}`.",
                    ));
                }
                for (kname, kspan) in bad_keys {
                    let sp = prog.span_of(mod_id, kspan);
                    let suggestion = oxide_core::ui_host::nearest_host_style_prop(&kname)
                        .map_or_else(
                            || {
                                "Use a valid PocketJS `StyleProps` key (e.g. `width`, `height`, `bgColor`, `opacity`, `translateX`, `rotate`, `originX`, `originY`).".to_owned()
                            },
                            |sug| format!("Replace unknown style key `{kname}` with `{sug}`."),
                        );
                    prog.diagnostics.push(UiDiagnostic::error(
                        "PUI504",
                        sp,
                        format!("Unknown PocketJS `style` property `{kname}`."),
                        suggestion,
                    ));
                }
                return;
            }

            if !is_host_tag {
                return;
            }

            // On a host element, allow `style={props.style}` or destructured `style={style}`
            // forwarding inside non-root components.
            let forwards_style_prop = !is_root_or_focus_component(prog, mod_id, owner_fn)
                && (ops[r.clone()].iter().any(|sop| {
                    matches!(sop.op, IrOp::Bytecode(Instruction::GetField(kc))
                        if ir_const_string(func, kc).as_deref() == Some("style"))
                }) || is_destructured_style_local(
                    &prog.modules[mod_id].tree,
                    owner_fn,
                    r.clone(),
                ))
                && !ops[r.clone()].iter().any(|sop| {
                    matches!(
                        sop.op,
                        IrOp::Bytecode(
                            Instruction::Call(_)
                                | Instruction::CallMethod(_)
                                | Instruction::Construct(_)
                        ) | IrOp::TemplateCall { .. }
                    )
                });
            if !forwards_style_prop {
                let sp = prog.span_of(mod_id, *expr_span);
                prog.diagnostics.push(UiDiagnostic::error(
                    "PUI504",
                    sp,
                    "Unsupported `style={...}` expression on a host element cannot be lowered to PocketJS `setProp` calls.",
                    "Write an inline object literal `style={{ prop: value }}` or forward `style={props.style}` from a child component.",
                ));
            }
        }
    }
}

fn is_destructured_style_local(
    tree: &crate::engine::compiler::FunctionTree,
    owner_fn: FunctionId,
    range: Range<usize>,
) -> bool {
    let func = &tree.functions[owner_fn];
    if range.len() != 1 {
        return false;
    }
    let IrOp::Bytecode(Instruction::GetLocal(target_loc) | Instruction::GetLocalCheck(target_loc)) =
        func.ops[range.start].op
    else {
        return false;
    };
    let mut saw_style_get = false;
    let mut any_style_get = false;
    for (idx, sop) in func.ops.iter().enumerate() {
        if idx >= range.start {
            break;
        }
        match sop.op {
            IrOp::Bytecode(Instruction::GetField(kc) | Instruction::GetField2(kc))
                if ir_const_string(func, kc).as_deref() == Some("style") =>
            {
                saw_style_get = true;
                any_style_get = true;
            }
            IrOp::Bytecode(
                Instruction::InitializeLocal(dst)
                | Instruction::PutLocal(dst)
                | Instruction::PutLocalCheck(dst)
                | Instruction::SetLocal(dst)
                | Instruction::SetLocalCheck(dst),
            ) => {
                if dst == target_loc && saw_style_get {
                    return true;
                }
                saw_style_get = false;
            }
            _ => {}
        }
    }
    if any_style_get {
        let is_named_style = func.bindings.iter().any(|b| {
            b.storage == crate::engine::compiler::model::bindings::BindingStorage::Local(target_loc)
                && tree.names.name(b.name) == "style"
        });
        if is_named_style {
            return true;
        }
    }
    false
}

fn is_root_or_focus_component(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
) -> bool {
    if prog.modules[mod_id].role != ModuleRole::App {
        return false;
    }
    if let Some(app) = &prog.app
        && let Some(ResolvedSymbol::Component(root_cid)) = app.view_sym
        && prog.components[root_cid].module_id == mod_id
        && prog.components[root_cid].fn_id == owner_fn
    {
        return true;
    }
    prog.modules[mod_id]
        .tree
        .ui_meta
        .param_types
        .iter()
        .any(|(fid, pidx, ty)| {
            *fid == owner_fn
                && *pidx == 0
                && matches!(
                    ty,
                    crate::engine::compiler::ui::front_end::UiTypeExpr::Ref { name, .. }
                        if name == "Focus"
                )
        })
}

/// Decompose an untagged template literal (`PushConstant(prefix); GetField2("concat"); ...; TemplateCall`)
/// or `+` string concatenation into statically enumerable parts (static strings + string-valued ternaries).
fn decompose_template_class_parts(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    raw_range: Range<usize>,
    depth: usize,
    out_choices: &mut Vec<Vec<String>>,
    out_inputs: &mut Vec<CondClassInput>,
) -> bool {
    if depth >= 6 {
        return false;
    }
    let range = unwrap_const_local_init_range(prog, mod_id, owner_fn, raw_range);
    let r = trim_noop_marks(prog, mod_id, owner_fn, range);
    if r.is_empty() {
        return false;
    }
    let func = &prog.modules[mod_id].tree.functions[owner_fn];
    let ops = &func.ops;

    // 1. Single static string literal (do NOT treat `false`/`null`/`undefined` as empty because
    //    template stringification turns them into `"false"`/`"null"`/`"undefined"`!)
    if r.len() == 1
        && let IrOp::PushConstant(c) | IrOp::Bytecode(Instruction::PushConst(c)) = ops[r.start].op
        && let Some(s) = ir_const_string(func, c)
    {
        if !s.is_empty() {
            out_choices.push(vec![s]);
        }
        return true;
    }

    // 2. Untagged template literal: `PushConstant(prefix); GetField2("concat"); <args...>; TemplateCall { argument_count, method: true }`
    if r.len() >= 3
        && let IrOp::TemplateCall {
            argument_count,
            method: true,
        } = ops[r.end - 1].op
        && let IrOp::PushConstant(pc) | IrOp::Bytecode(Instruction::PushConst(pc)) = ops[r.start].op
        && let Some(prefix_s) = ir_const_string(func, pc)
        && let IrOp::Bytecode(Instruction::GetField2(mc)) = ops[r.start + 1].op
        && ir_const_string(func, mc).as_deref() == Some("concat")
        && let Some(arg_slices) =
            split_balanced_arg_slices(ops, (r.start + 2)..(r.end - 1), argument_count as usize)
    {
        if !prefix_s.is_empty() {
            out_choices.push(vec![prefix_s]);
        }
        for ar in arg_slices {
            if !decompose_template_class_parts(
                prog,
                mod_id,
                owner_fn,
                ar,
                depth + 1,
                out_choices,
                out_inputs,
            ) {
                return false;
            }
        }
        return true;
    }

    // 3. String `+` concatenation
    if r.len() >= 3
        && matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::Add))
        && let Some(pair) = split_balanced_arg_slices(ops, r.start..(r.end - 1), 2)
    {
        return decompose_template_class_parts(
            prog,
            mod_id,
            owner_fn,
            pair[0].clone(),
            depth + 1,
            out_choices,
            out_inputs,
        ) && decompose_template_class_parts(
            prog,
            mod_id,
            owner_fn,
            pair[1].clone(),
            depth + 1,
            out_choices,
            out_inputs,
        );
    }

    // 4. Pure string-valued ternary chain `c0 ? "s0" : c1 ? "s1" : "sK"` (every arm MUST be a string!)
    if let Some((branches, inp)) = match_strict_string_ternary(prog, mod_id, owner_fn, r) {
        out_choices.push(branches);
        out_inputs.push(inp);
        return true;
    }

    false
}

fn match_strict_string_const(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
) -> Option<String> {
    resolve_static_string_const(prog, mod_id, owner_fn, range, false, 0)
}

fn match_strict_string_ternary(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    r: Range<usize>,
) -> Option<(Vec<String>, CondClassInput)> {
    let ops = &prog.modules[mod_id].tree.functions[owner_fn].ops;
    let mut cond_ranges = Vec::new();
    let mut branch_strings = Vec::new();
    let mut cur = r;
    loop {
        if let Some(tail_s) = match_strict_string_const(prog, mod_id, owner_fn, cur.clone()) {
            branch_strings.push(tail_s);
            break;
        }
        let mut matched_arm = None;
        for idx in cur.start..cur.end {
            if let IrOp::Bytecode(Instruction::IfFalse(else_t)) = ops[idx].op {
                let else_pc = else_t as usize;
                if else_pc > idx + 1
                    && else_pc < cur.end
                    && let IrOp::Bytecode(Instruction::Goto(end_t)) = ops[else_pc - 1].op
                    && (end_t as usize) == cur.end
                    && let Some(then_s) =
                        match_strict_string_const(prog, mod_id, owner_fn, (idx + 1)..(else_pc - 1))
                {
                    matched_arm = Some((cur.start..idx, then_s, else_pc..cur.end));
                    break;
                }
            }
        }
        let (c_range, then_s, rest) = matched_arm?;
        if c_range.is_empty() {
            return None;
        }
        cond_ranges.push(c_range);
        branch_strings.push(then_s);
        cur = trim_noop_marks(prog, mod_id, owner_fn, rest);
    }

    if cond_ranges.len() == 1 && branch_strings.len() == 2 {
        Some((
            branch_strings,
            CondClassInput::Bool {
                cond_range: cond_ranges.remove(0),
                true_choice: 0,
                false_choice: 1,
            },
        ))
    } else if !cond_ranges.is_empty() {
        let choice_count = branch_strings.len();
        Some((
            branch_strings,
            CondClassInput::MultiBranch {
                cond_ranges,
                choice_count,
            },
        ))
    } else {
        None
    }
}

fn compile_enumerable_template_class_expr(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    expr_range: Range<usize>,
    expr_span: Span,
    loc: StyleLocation,
    compiler: &mut StyleNumberer,
    extra_style_map: &mut BTreeMap<String, i32>,
    strict_mode: bool,
) -> Option<CompiledClassAttr> {
    let mut part_choices: Vec<Vec<String>> = Vec::new();
    let mut inputs: Vec<CondClassInput> = Vec::new();
    if !decompose_template_class_parts(
        prog,
        mod_id,
        owner_fn,
        expr_range,
        0,
        &mut part_choices,
        &mut inputs,
    ) {
        return None;
    }

    let mut total_combos = 1usize;
    for ch in &part_choices {
        total_combos = total_combos.saturating_mul(ch.len().max(1));
        if total_combos > crate::engine::compiler::ui::style::MAX_CONDITIONAL_COMBINATIONS {
            let ui_span = prog.span_of(mod_id, expr_span);
            prog.diagnostics.push(UiDiagnostic::for_code(
                "PUI502",
                strict_mode,
                ui_span,
                format!(
                    "Conditional template `class={{...}}` expands to more than {} style combinations.",
                    crate::engine::compiler::ui::style::MAX_CONDITIONAL_COMBINATIONS
                ),
                "Reduce the number of conditional branches in `class` or move varying numeric properties to `style={{ ... }}`.",
            ));
            return Some(CompiledClassAttr::Static(STYLE_ID_NONE));
        }
    }

    let mut combined_strings = vec![String::new()];
    for choices in &part_choices {
        let mut next = Vec::with_capacity(combined_strings.len() * choices.len());
        for prefix in &combined_strings {
            for piece in choices {
                let mut s = String::with_capacity(prefix.len() + piece.len());
                s.push_str(prefix);
                s.push_str(piece);
                next.push(s);
            }
        }
        combined_strings = next;
    }

    let mut combo_style_ids = Vec::with_capacity(combined_strings.len());
    for full_lit in &combined_strings {
        match compiler.number_class_literal(full_lit, Some(loc.clone())) {
            Ok(sid) => {
                record_style_mapping(extra_style_map, full_lit, sid);
                combo_style_ids.push(sid);
            }
            Err(sdiags) => {
                for sd in sdiags {
                    push_style_diagnostic(prog, mod_id, expr_span, false, sd, strict_mode);
                }
                combo_style_ids.push(STYLE_ID_NONE);
            }
        }
    }

    if inputs.is_empty() {
        Some(CompiledClassAttr::Static(
            combo_style_ids.first().copied().unwrap_or(STYLE_ID_NONE),
        ))
    } else {
        Some(CompiledClassAttr::Cartesian {
            owner_fn,
            inputs,
            combo_style_ids,
        })
    }
}

fn collect_pushed_string_literals_in_slice(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    raw_range: Range<usize>,
) -> Vec<String> {
    let range = unwrap_const_local_init_range(prog, mod_id, owner_fn, raw_range);
    let func = &prog.modules[mod_id].tree.functions[owner_fn];
    let mut out = Vec::new();
    for idx in range.clone() {
        let sop = &func.ops[idx];
        let c_opt = match sop.op {
            IrOp::PushConstant(c) | IrOp::Bytecode(Instruction::PushConst(c)) => Some(c),
            _ => None,
        };
        if idx + 1 < range.end
            && matches!(
                func.ops[idx + 1].op,
                IrOp::Bytecode(
                    Instruction::StrictEq
                        | Instruction::StrictNeq
                        | Instruction::Eq
                        | Instruction::Neq
                )
            )
        {
            continue;
        }
        if let Some(c) = c_opt
            && let Some(lit) = ir_const_string(func, c)
        {
            let trimmed = lit.trim().to_owned();
            if !trimmed.is_empty() && !out.contains(&trimmed) {
                out.push(trimmed);
            }
        }
    }
    out
}

fn local_derives_from_param0(
    func: &crate::engine::compiler::model::ir::function::FunctionIr,
    target_loc: u16,
) -> bool {
    let mut saw_arg0 = false;
    for sop in &func.ops {
        match sop.op {
            IrOp::Bytecode(Instruction::GetArg(0)) => saw_arg0 = true,
            IrOp::Bytecode(
                Instruction::InitializeLocal(dst)
                | Instruction::PutLocal(dst)
                | Instruction::PutLocalCheck(dst)
                | Instruction::SetLocal(dst)
                | Instruction::SetLocalCheck(dst),
            ) => {
                if dst == target_loc && saw_arg0 {
                    return true;
                }
                saw_arg0 = false;
            }
            IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_) => {}
            _ => saw_arg0 = false,
        }
    }
    false
}

fn is_destructured_class_local(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
) -> bool {
    let tree = &prog.modules[mod_id].tree;
    let func = &tree.functions[owner_fn];
    let r = trim_noop_marks(prog, mod_id, owner_fn, range);
    if r.is_empty() {
        return false;
    }
    // Check direct local read (including `cls ?? "fallback"` / `cls || ""`)
    let mut candidate_locs = Vec::new();
    for idx in r {
        match func.ops[idx].op {
            IrOp::Bytecode(Instruction::GetLocal(loc) | Instruction::GetLocalCheck(loc)) => {
                if !candidate_locs.contains(&loc) {
                    candidate_locs.push(loc);
                }
            }
            IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                // Destructured class local captured inside a nested `<For>` / `<Show>` closure
                if prog
                    .resolve_fn_closure_symbol(mod_id, owner_fn, cv)
                    .is_none()
                    && prog.resolve_fn_global_name(mod_id, owner_fn, cv).is_none()
                    && let Some(cvar) = func.closure_variables.get(usize::from(cv))
                    && let Some(cname) = closure_name_string(func, cvar.name)
                    && (cname == "class" || cname == "cls" || cname.ends_with("Class"))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    for target_loc in candidate_locs {
        let mut saw_class_get = false;
        let mut any_class_get = false;
        for sop in &func.ops {
            match sop.op {
                IrOp::Bytecode(Instruction::GetField(kc) | Instruction::GetField2(kc))
                    if ir_const_string(func, kc)
                        .is_some_and(|n| n == "class" || n.ends_with("Class")) =>
                {
                    saw_class_get = true;
                    any_class_get = true;
                }
                IrOp::Bytecode(
                    Instruction::InitializeLocal(dst)
                    | Instruction::PutLocal(dst)
                    | Instruction::PutLocalCheck(dst)
                    | Instruction::SetLocal(dst)
                    | Instruction::SetLocalCheck(dst),
                ) => {
                    if dst == target_loc && saw_class_get {
                        return true;
                    }
                    saw_class_get = false;
                }
                _ => {}
            }
        }
        if any_class_get {
            let is_named_class = func.bindings.iter().any(|b| {
                b.storage
                    == crate::engine::compiler::model::bindings::BindingStorage::Local(target_loc)
                    && {
                        let nm = tree.names.name(b.name);
                        nm == "class" || nm.ends_with("Class")
                    }
            });
            if is_named_class {
                return true;
            }
        }
    }
    false
}

fn slice_forwards_class_prop(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    raw_range: Range<usize>,
) -> bool {
    let range = unwrap_const_local_init_range(prog, mod_id, owner_fn, raw_range);
    let func = &prog.modules[mod_id].tree.functions[owner_fn];
    for idx in range.clone() {
        if let IrOp::Bytecode(Instruction::GetField(kc)) = func.ops[idx].op
            && let Some(fnm) = ir_const_string(func, kc)
            && (fnm == "class" || fnm.ends_with("Class"))
        {
            if prog.modules[mod_id].role != ModuleRole::App {
                return true;
            }
            // Verify receiver of `.class` / `.*Class` is `props` (`Arg(0)` or an enclosing component prop),
            // not a module-level variable or global object.
            let mut prev = idx;
            while prev > range.start
                && matches!(
                    func.ops[prev - 1].op,
                    IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_)
                )
            {
                prev -= 1;
            }
            if prev > range.start {
                match func.ops[prev - 1].op {
                    IrOp::Bytecode(Instruction::GetArg(0)) => return true,
                    IrOp::Bytecode(Instruction::GetLocal(l) | Instruction::GetLocalCheck(l))
                        if local_derives_from_param0(func, l) =>
                    {
                        return true;
                    }
                    IrOp::Bytecode(
                        Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv),
                    ) if prog
                        .resolve_fn_closure_symbol(mod_id, owner_fn, cv)
                        .is_none()
                        && prog.resolve_fn_global_name(mod_id, owner_fn, cv).is_none() =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
        }
    }
    is_destructured_class_local(prog, mod_id, owner_fn, range)
}

fn precompile_string_literals_in_slice(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
    prop_class_candidates: &[String],
    loc: Option<StyleLocation>,
    compiler: &mut StyleNumberer,
    extra_style_map: &mut BTreeMap<String, i32>,
) {
    for lit in collect_pushed_string_literals_in_slice(prog, mod_id, owner_fn, range.clone()) {
        if let Ok(sid) = compiler.number_class_literal(&lit, loc.clone()) {
            record_style_mapping(extra_style_map, &lit, sid);
        }
    }

    // Also enumerate Cartesian `cx(...)` combinations across enumerable segments + prop defaults/candidates!
    if let Some(arg_ranges) = match_cx_call_args(prog, mod_id, owner_fn, range) {
        let mut approx_segments = Vec::with_capacity(arg_ranges.len());
        let mut total_combos = 1usize;
        for ar in arg_ranges {
            if let Some((seg, _)) = classify_class_segment(prog, mod_id, owner_fn, ar.clone()) {
                let count = match &seg {
                    ClassSegment::Static(_) => 1,
                    ClassSegment::Optional(_) => 2,
                    ClassSegment::Branches(bs) => bs.len().max(1),
                };
                total_combos = total_combos.saturating_mul(count);
                approx_segments.push(seg);
            } else {
                let forwards_prop = slice_forwards_class_prop(prog, mod_id, owner_fn, ar.clone());
                let mut cands = collect_pushed_string_literals_in_slice(prog, mod_id, owner_fn, ar);
                if (cands.is_empty() || forwards_prop) && !cands.iter().any(String::is_empty) {
                    cands.insert(0, String::new());
                }
                if forwards_prop {
                    for pc in prop_class_candidates {
                        if total_combos.saturating_mul(cands.len() + 1) <= 1024
                            && !cands.contains(pc)
                        {
                            cands.push(pc.clone());
                        }
                    }
                }
                total_combos = total_combos.saturating_mul(cands.len().max(1));
                approx_segments.push(ClassSegment::Branches(cands));
            }
        }
        if total_combos <= 1024
            && let Ok(combos) = compiler.enumerate_conditional_segments(&approx_segments, loc)
        {
            for c in combos {
                record_style_mapping(extra_style_map, &c.combined_literal, c.style_id);
            }
        }
    }
}

fn is_allowed_prop_class_forward(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
) -> bool {
    if prog.modules[mod_id].role != ModuleRole::App {
        return true;
    }
    // Root `defineApp({ view })` component and any `Focus<...>` param-0 component receive a model slice,
    // never a `props` bag!
    if let Some(app) = &prog.app
        && let Some(ResolvedSymbol::Component(root_cid)) = app.view_sym
        && prog.components[root_cid].module_id == mod_id
        && prog.components[root_cid].fn_id == owner_fn
    {
        return false;
    }
    let tree = &prog.modules[mod_id].tree;
    let takes_focus = tree.ui_meta.param_types.iter().any(|(fid, pidx, ty)| {
        *fid == owner_fn
            && *pidx == 0
            && matches!(
                ty,
                crate::engine::compiler::ui::front_end::UiTypeExpr::Ref { name, .. }
                    if name == "Focus"
            )
    });
    if takes_focus {
        return false;
    }

    // If `cx(...)` is used with a forwarded `props.class` segment, verify every non-enumerable arg
    // is itself a prop forward without string concatenation or arbitrary calls.
    if let Some(arg_ranges) = match_cx_call_args(prog, mod_id, owner_fn, range.clone()) {
        return arg_ranges.into_iter().all(|ar| {
            classify_class_segment(prog, mod_id, owner_fn, ar.clone()).is_some()
                || is_allowed_prop_class_forward(prog, mod_id, owner_fn, ar)
        });
    }

    // Reject template literals (`TemplateCall`), concatenation (`Add`), method calls, or arbitrary function calls.
    for sop in &tree.functions[owner_fn].ops[range.clone()] {
        if matches!(
            sop.op,
            IrOp::TemplateCall { .. }
                | IrOp::Bytecode(
                    Instruction::Add
                        | Instruction::Call(_)
                        | Instruction::CallMethod(_)
                        | Instruction::Construct(_)
                )
        ) {
            return false;
        }
    }
    slice_forwards_class_prop(prog, mod_id, owner_fn, range)
}

fn trim_noop_marks(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    mut range: Range<usize>,
) -> Range<usize> {
    let ops = &prog.modules[mod_id].tree.functions[owner_fn].ops;
    while range.start < range.end
        && matches!(
            ops[range.start].op,
            IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_)
        )
    {
        range.start += 1;
    }
    while range.end > range.start
        && matches!(
            ops[range.end - 1].op,
            IrOp::UiMark(_) | IrOp::EnterScope(_) | IrOp::LeaveScope(_)
        )
    {
        range.end -= 1;
    }
    range
}

fn trim_const_expr_range(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
) -> Range<usize> {
    let mut r = trim_noop_marks(prog, mod_id, owner_fn, range);
    let ops = &prog.modules[mod_id].tree.functions[owner_fn].ops;
    while r.end > r.start
        && matches!(
            ops[r.end - 1].op,
            IrOp::UiMark(_)
                | IrOp::EnterScope(_)
                | IrOp::LeaveScope(_)
                | IrOp::Bytecode(Instruction::SetName(_))
        )
    {
        r.end -= 1;
    }
    r
}

fn extract_static_object_field_range(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    obj_range: Range<usize>,
    field_name: &str,
    depth: usize,
) -> Option<(ModuleId, FunctionId, Range<usize>)> {
    if depth > 8 {
        return None;
    }
    let unwrapped = unwrap_const_local_init_range(prog, mod_id, owner_fn, obj_range);
    let r = trim_const_expr_range(prog, mod_id, owner_fn, unwrapped);
    if r.is_empty() {
        return None;
    }
    let func = &prog.modules[mod_id].tree.functions[owner_fn];
    let ops = &func.ops;

    if r.len() == 1
        && let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[r.start].op
    {
        if let Some(ResolvedSymbol::Const(cidx)) =
            prog.resolve_fn_closure_symbol(mod_id, owner_fn, cv)
            && let Some(lc) = prog.consts.get(cidx)
            && lc.is_const_decl
            && let Some(init_r) = lc.init_ops.clone()
            && (lc.module_id != mod_id || owner_fn != 0 || init_r != r)
        {
            return extract_static_object_field_range(
                prog,
                lc.module_id,
                0,
                init_r,
                field_name,
                depth + 1,
            );
        }
        return None;
    }

    // Nested static object projection (`THEME.button.primary`): resolve parent object first.
    if r.len() >= 2
        && let IrOp::Bytecode(Instruction::GetField(parent_kc)) = ops[r.end - 1].op
    {
        let parent_name = ir_const_string(func, parent_kc)?;
        let (pm, pf, pr) = extract_static_object_field_range(
            prog,
            mod_id,
            owner_fn,
            r.start..(r.end - 1),
            &parent_name,
            depth + 1,
        )?;
        return extract_static_object_field_range(prog, pm, pf, pr, field_name, depth + 1);
    }

    // `defineTheme({ ... })` 1-arg wrapper call
    if r.len() >= 3
        && matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::Call(1)))
        && let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
            ops[r.start].op
        && prog.resolve_fn_closure_symbol(mod_id, owner_fn, cv)
            == Some(ResolvedSymbol::Intrinsic(IntrinsicKind::DefineTheme))
    {
        return extract_static_object_field_range(
            prog,
            mod_id,
            owner_fn,
            (r.start + 1)..(r.end - 1),
            field_name,
            depth + 1,
        );
    }

    // `Object.freeze({ ... })` 1-arg wrapper call
    if r.len() >= 4
        && matches!(
            ops[r.end - 1].op,
            IrOp::Bytecode(Instruction::CallMethod(1))
        )
        && let IrOp::Bytecode(Instruction::GetField2(fk)) = ops[r.start + 1].op
        && ir_const_string(func, fk).as_deref() == Some("freeze")
    {
        return extract_static_object_field_range(
            prog,
            mod_id,
            owner_fn,
            (r.start + 2)..(r.end - 1),
            field_name,
            depth + 1,
        );
    }

    // Plain object literal `{ k0: v0, ...base, k1: v1 }`
    if !matches!(ops[r.start].op, IrOp::Bytecode(Instruction::Object)) {
        return None;
    }
    let mut matched = None;
    let mut p = r.start + 1;
    while p < r.end {
        while p < r.end
            && matches!(
                ops[p].op,
                IrOp::UiMark(_)
                    | IrOp::EnterScope(_)
                    | IrOp::LeaveScope(_)
                    | IrOp::Bytecode(Instruction::SetName(_))
            )
        {
            p += 1;
        }
        if p >= r.end {
            break;
        }
        let ve = find_n_values_end_until(ops, p, r.end, 1, |ve| {
            ve < r.end
                && matches!(
                    ops[ve].op,
                    IrOp::Bytecode(Instruction::DefineField(_) | Instruction::CopyDataProperties)
                )
        })?;
        match ops[ve].op {
            IrOp::Bytecode(Instruction::DefineField(kc)) => {
                if ir_const_string(func, kc).as_deref() == Some(field_name) {
                    matched = Some((mod_id, owner_fn, p..ve));
                }
            }
            IrOp::Bytecode(Instruction::CopyDataProperties) => {
                if let Some(spread_found) = extract_static_object_field_range(
                    prog,
                    mod_id,
                    owner_fn,
                    p..ve,
                    field_name,
                    depth + 1,
                ) {
                    matched = Some(spread_found);
                }
            }
            _ => return None,
        }
        p = ve + 1;
    }
    matched
}

fn resolve_static_string_const(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
    allow_falsy_empty: bool,
    depth: usize,
) -> Option<String> {
    if depth > 8 {
        return None;
    }
    let unwrapped = unwrap_const_local_init_range(prog, mod_id, owner_fn, range);
    let r = trim_const_expr_range(prog, mod_id, owner_fn, unwrapped);
    if r.is_empty() {
        return None;
    }
    let func = &prog.modules[mod_id].tree.functions[owner_fn];
    let ops = &func.ops;

    if r.len() == 1 {
        return match ops[r.start].op {
            IrOp::PushConstant(c) | IrOp::Bytecode(Instruction::PushConst(c)) => {
                ir_const_string(func, c)
            }
            IrOp::Bytecode(Instruction::PushFalse | Instruction::Null | Instruction::Undefined)
                if allow_falsy_empty =>
            {
                Some(String::new())
            }
            IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) => {
                if let Some(ResolvedSymbol::Const(cidx)) =
                    prog.resolve_fn_closure_symbol(mod_id, owner_fn, cv)
                    && let Some(lc) = prog.consts.get(cidx)
                    && lc.is_const_decl
                    && let Some(init_r) = lc.init_ops.clone()
                    && (lc.module_id != mod_id || owner_fn != 0 || init_r != r)
                {
                    return resolve_static_string_const(
                        prog,
                        lc.module_id,
                        0,
                        init_r,
                        allow_falsy_empty,
                        depth + 1,
                    );
                }
                None
            }
            _ => None,
        };
    }

    // Static object property access: `WIN98.btn`, `THEME.button.primary`
    if r.len() >= 2
        && let IrOp::Bytecode(Instruction::GetField(kc)) = ops[r.end - 1].op
    {
        let fname = ir_const_string(func, kc)?;
        let (fm, ff, fr) = extract_static_object_field_range(
            prog,
            mod_id,
            owner_fn,
            r.start..(r.end - 1),
            &fname,
            depth + 1,
        )?;
        return resolve_static_string_const(prog, fm, ff, fr, false, depth + 1);
    }

    // Static string `+` concatenation: `BASE + " px-2"`
    if r.len() >= 3
        && matches!(ops[r.end - 1].op, IrOp::Bytecode(Instruction::Add))
        && let Some(parts) = split_balanced_arg_slices(ops, r.start..(r.end - 1), 2)
    {
        let s0 = resolve_static_string_const(
            prog,
            mod_id,
            owner_fn,
            parts[0].clone(),
            false,
            depth + 1,
        )?;
        let s1 = resolve_static_string_const(
            prog,
            mod_id,
            owner_fn,
            parts[1].clone(),
            false,
            depth + 1,
        )?;
        return Some(format!("{s0}{s1}"));
    }

    // Static untagged template literal: `` `${WIN98.btn} px-2` ``
    if r.len() >= 3
        && let IrOp::TemplateCall {
            argument_count,
            method: true,
        } = ops[r.end - 1].op
        && let IrOp::PushConstant(pc) | IrOp::Bytecode(Instruction::PushConst(pc)) = ops[r.start].op
        && let IrOp::Bytecode(Instruction::GetField2(ck)) = ops[r.start + 1].op
        && ir_const_string(func, ck).as_deref() == Some("concat")
    {
        let mut out = ir_const_string(func, pc)?;
        let arg_slices =
            split_balanced_arg_slices(ops, (r.start + 2)..(r.end - 1), argument_count as usize)?;
        for ar in arg_slices {
            let piece = resolve_static_string_const(prog, mod_id, owner_fn, ar, false, depth + 1)?;
            out.push_str(&piece);
        }
        return Some(out);
    }

    None
}

fn match_single_string_const(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
) -> Option<String> {
    resolve_static_string_const(prog, mod_id, owner_fn, range, true, 0)
}

fn classify_class_segment(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    raw_range: Range<usize>,
) -> Option<(ClassSegment, Option<CondClassInput>)> {
    let range = unwrap_const_local_init_range(prog, mod_id, owner_fn, raw_range);
    let r = trim_noop_marks(prog, mod_id, owner_fn, range);
    if r.is_empty() {
        return None;
    }

    // 1. Static string literal (or `false`/`null`/`undefined` in `cx(...)`)
    if let Some(s) = match_single_string_const(prog, mod_id, owner_fn, r.clone()) {
        return Some((ClassSegment::Static(s), None));
    }

    // 2. Logical-AND `cond && "cls"` (`<cond>; Dup; IfFalse(end); Drop; "cls"`)
    let ops = &prog.modules[mod_id].tree.functions[owner_fn].ops;
    for idx in r.start..r.end.saturating_sub(3) {
        if matches!(ops[idx].op, IrOp::Bytecode(Instruction::Dup))
            && let IrOp::Bytecode(Instruction::IfFalse(t)) = ops[idx + 1].op
            && (t as usize) == r.end
            && matches!(ops[idx + 2].op, IrOp::Bytecode(Instruction::Drop))
            && let Some(rhs_str) =
                match_single_string_const(prog, mod_id, owner_fn, (idx + 3)..r.end)
        {
            let cond_range = r.start..idx;
            if !cond_range.is_empty() {
                return Some((
                    ClassSegment::Branches(vec![String::new(), rhs_str]),
                    Some(CondClassInput::Bool {
                        cond_range,
                        true_choice: 1,
                        false_choice: 0,
                    }),
                ));
            }
        }
    }

    // 3. Multi-arm ternary chain `c0 ? "s0" : c1 ? "s1" : ... : "sK"`
    let mut cond_ranges = Vec::new();
    let mut branch_strings = Vec::new();
    let mut cur = r;
    loop {
        if let Some(tail_s) = match_single_string_const(prog, mod_id, owner_fn, cur.clone()) {
            branch_strings.push(tail_s);
            break;
        }
        let mut matched_arm = None;
        for idx in cur.start..cur.end {
            if let IrOp::Bytecode(Instruction::IfFalse(else_t)) = ops[idx].op {
                let else_pc = else_t as usize;
                if else_pc > idx + 1
                    && else_pc < cur.end
                    && let IrOp::Bytecode(Instruction::Goto(end_t)) = ops[else_pc - 1].op
                    && (end_t as usize) == cur.end
                    && let Some(then_s) =
                        match_single_string_const(prog, mod_id, owner_fn, (idx + 1)..(else_pc - 1))
                {
                    matched_arm = Some((cur.start..idx, then_s, else_pc..cur.end));
                    break;
                }
            }
        }
        let (c_range, then_s, rest) = matched_arm?;
        if c_range.is_empty() {
            return None;
        }
        cond_ranges.push(c_range);
        branch_strings.push(then_s);
        cur = trim_noop_marks(prog, mod_id, owner_fn, rest);
    }

    if cond_ranges.len() == 1 && branch_strings.len() == 2 {
        Some((
            ClassSegment::Branches(branch_strings),
            Some(CondClassInput::Bool {
                cond_range: cond_ranges.remove(0),
                true_choice: 0,
                false_choice: 1,
            }),
        ))
    } else if !cond_ranges.is_empty() {
        let choice_count = branch_strings.len();
        Some((
            ClassSegment::Branches(branch_strings),
            Some(CondClassInput::MultiBranch {
                cond_ranges,
                choice_count,
            }),
        ))
    } else {
        None
    }
}

fn match_cx_call_args(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    owner_fn: FunctionId,
    range: Range<usize>,
) -> Option<Vec<Range<usize>>> {
    let r = trim_noop_marks(prog, mod_id, owner_fn, range);
    if r.len() < 2 {
        return None;
    }
    let ops = &prog.modules[mod_id].tree.functions[owner_fn].ops;
    let IrOp::Bytecode(Instruction::GetVarRef(cv) | Instruction::GetVarRefCheck(cv)) =
        ops[r.start].op
    else {
        return None;
    };
    if prog.resolve_fn_closure_symbol(mod_id, owner_fn, cv)
        != Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Cx))
    {
        return None;
    }
    let IrOp::Bytecode(Instruction::Call(argc_u16)) = ops[r.end - 1].op else {
        return None;
    };
    let argc = usize::from(argc_u16);
    if argc == 0 {
        return Some(Vec::new());
    }
    split_balanced_arg_slices(ops, (r.start + 1)..(r.end - 1), argc)
}

/// Partition `ops[slice]` into `argc` consecutive sub-expressions, each advancing stack height by `+1`
/// with all internal branch targets remaining inside that sub-expression and no subsequent instruction
/// reading or popping earlier argument slots!
pub(in crate::engine::compiler) fn split_balanced_arg_slices(
    ops: &[crate::engine::compiler::model::ir::SpannedIrOp],
    slice: Range<usize>,
    argc: usize,
) -> Option<Vec<Range<usize>>> {
    if argc == 0 {
        return slice.is_empty().then_some(Vec::new());
    }
    if slice.is_empty() {
        return None;
    }

    let len = slice.len();
    let mut heights: Vec<Option<i32>> = vec![None; len + 1];
    heights[0] = Some(0);
    let mut step_floor: Vec<i32> = vec![i32::MAX; len];
    let mut max_jump_end_from = vec![0usize; len];

    for rel in 0..len {
        let abs = slice.start + rel;
        let Some(h) = heights[rel] else {
            continue;
        };
        match &ops[abs].op {
            IrOp::UiMark(_)
            | IrOp::EnterScope(_)
            | IrOp::LeaveScope(_)
            | IrOp::ParameterInitializationEnd => {
                step_floor[rel] = h;
                heights[rel + 1] = Some(h);
                max_jump_end_from[rel] = abs + 1;
            }
            IrOp::PushConstant(_) | IrOp::MakeClosure(_) | IrOp::UiJsx(_) => {
                step_floor[rel] = h;
                heights[rel + 1] = Some(h + 1);
                max_jump_end_from[rel] = abs + 1;
            }
            IrOp::TemplateCall {
                argument_count,
                method,
            } => {
                let pops = *argument_count as i32 + i32::from(*method) + 1;
                let floor = h - pops;
                if floor < 0 {
                    return None;
                }
                step_floor[rel] = floor;
                heights[rel + 1] = Some(floor + 1);
                max_jump_end_from[rel] = abs + 1;
            }
            IrOp::Bytecode(insn) => {
                let (pops, pushes, jump_t) = insn_stack_effect(insn)?;
                let floor = h - pops;
                if floor < 0 {
                    return None;
                }
                step_floor[rel] = floor;
                let next_h = floor + pushes;
                if let Some(t) = jump_t {
                    let t_abs = t as usize;
                    if t_abs <= abs || t_abs > slice.end {
                        return None;
                    }
                    max_jump_end_from[rel] = t_abs;
                    let t_rel = t_abs - slice.start;
                    heights[t_rel] = Some(next_h);
                    if matches!(insn, Instruction::Goto(_)) {
                        continue;
                    }
                } else {
                    max_jump_end_from[rel] = abs + 1;
                }
                heights[rel + 1] = Some(next_h);
            }
            _ => return None,
        }
    }

    if heights[len] != Some(argc as i32) {
        return None;
    }

    let mut suffix_min_floor = vec![i32::MAX; len + 1];
    for rel in (0..len).rev() {
        suffix_min_floor[rel] = suffix_min_floor[rel + 1].min(step_floor[rel]);
    }

    let mut out = Vec::with_capacity(argc);
    let mut arg_start_rel = 0usize;
    let mut furthest_jump_abs = slice.start;
    for k in 1..=argc {
        let target_h = k as i32;
        let mut found_end_rel = None;
        for (rel, &jump_end) in max_jump_end_from
            .iter()
            .enumerate()
            .take(len)
            .skip(arg_start_rel)
        {
            furthest_jump_abs = furthest_jump_abs.max(jump_end);
            let end_rel = rel + 1;
            let end_abs = slice.start + end_rel;
            if heights[end_rel] == Some(target_h)
                && furthest_jump_abs <= end_abs
                && suffix_min_floor[end_rel] >= target_h
                && (k < argc || end_rel == len)
            {
                found_end_rel = Some(end_rel);
                if k < argc {
                    break;
                }
            }
        }
        let end_rel = found_end_rel?;
        out.push((slice.start + arg_start_rel)..(slice.start + end_rel));
        arg_start_rel = end_rel;
    }
    (out.len() == argc && arg_start_rel == len).then_some(out)
}

/// Find the end index `end_idx` in `start_idx..=limit` where `target_values` net values have been
/// pushed onto the stack, all internal jumps stay within `start_idx..=end_idx`, no instruction
/// pops below `start_idx`'s stack base, no completed 0-stack statement boundary is crossed, and
/// `predicate(end_idx)` holds!
pub(in crate::engine::compiler) fn find_n_values_end_until(
    ops: &[crate::engine::compiler::model::ir::SpannedIrOp],
    start_idx: usize,
    limit: usize,
    target_values: i32,
    predicate: impl Fn(usize) -> bool,
) -> Option<usize> {
    let end_limit = limit.min(ops.len());
    let mut furthest_jump = start_idx;
    let mut reach: BTreeMap<usize, i32> = BTreeMap::new();
    reach.insert(start_idx, 0);

    for (idx, sop) in ops.iter().enumerate().take(end_limit).skip(start_idx) {
        let Some(&h) = reach.get(&idx) else {
            continue;
        };
        let next_idx = idx + 1;
        match &sop.op {
            IrOp::UiMark(_)
            | IrOp::EnterScope(_)
            | IrOp::LeaveScope(_)
            | IrOp::ParameterInitializationEnd => {
                reach.insert(next_idx, h);
                if h == target_values && furthest_jump <= next_idx && predicate(next_idx) {
                    return Some(next_idx);
                }
            }
            IrOp::PushConstant(_) | IrOp::MakeClosure(_) | IrOp::UiJsx(_) => {
                let nh = h + 1;
                reach.insert(next_idx, nh);
                if nh == target_values && furthest_jump <= next_idx && predicate(next_idx) {
                    return Some(next_idx);
                }
            }
            IrOp::TemplateCall {
                argument_count,
                method,
            } => {
                let pops = *argument_count as i32 + i32::from(*method) + 1;
                if h - pops < 0 {
                    return None;
                }
                let nh = h - pops + 1;
                reach.insert(next_idx, nh);
                if furthest_jump <= next_idx {
                    if nh == target_values && predicate(next_idx) {
                        return Some(next_idx);
                    }
                    if pops > 0 && nh == 0 {
                        return None;
                    }
                }
            }
            IrOp::Bytecode(insn) => {
                let (pops, pushes, jt) = insn_stack_effect(insn)?;
                if h - pops < 0 {
                    return None;
                }
                let nh = h - pops + pushes;
                if let Some(t) = jt {
                    let tu = t as usize;
                    if tu <= idx || tu > end_limit {
                        return None;
                    }
                    furthest_jump = furthest_jump.max(tu);
                    reach.insert(tu, nh);
                    if !matches!(insn, Instruction::Goto(_)) {
                        reach.insert(next_idx, nh);
                    }
                } else {
                    reach.insert(next_idx, nh);
                }
                if !matches!(insn, Instruction::Goto(_)) && furthest_jump <= next_idx {
                    if nh == target_values && predicate(next_idx) {
                        return Some(next_idx);
                    }
                    if pops > 0 && nh == 0 {
                        return None;
                    }
                }
            }
            _ => return None,
        }
    }
    None
}

/// Return `(pops, pushes, optional_jump_target)` for stack-height analysis of expression IR.
pub(crate) fn insn_stack_effect(insn: &Instruction) -> Option<(i32, i32, Option<u32>)> {
    match *insn {
        Instruction::IfFalse(t) | Instruction::IfTrue(t) => Some((1, 0, Some(t))),
        Instruction::Goto(t) => Some((0, 0, Some(t))),
        Instruction::Return
        | Instruction::ReturnDerived(_)
        | Instruction::Ret
        | Instruction::Throw
        | Instruction::ThrowReadOnly(_)
        | Instruction::ThrowRedeclaration(_)
        | Instruction::ThrowDeleteSuper
        | Instruction::ThrowIteratorMissingThrow
        | Instruction::Gosub(_)
        | Instruction::Catch(_)
        | Instruction::DropCatch
        | Instruction::NipCatch
        | Instruction::ForInStart
        | Instruction::ForInNext
        | Instruction::ForOfStart
        | Instruction::ForOfNext(_)
        | Instruction::ForAwaitOfStart
        | Instruction::ForAwaitOfNext
        | Instruction::InitialYield
        | Instruction::Yield
        | Instruction::YieldStar
        | Instruction::AsyncYieldStar
        | Instruction::Await => None,
        _ => {
            let (pops, pushes) = insn.stack_effect();
            Some((pops as i32, pushes as i32, None))
        }
    }
}

pub(crate) fn simple_insn_stack_delta(insn: &Instruction) -> Option<(i32, Option<u32>)> {
    let (pops, pushes, jt) = insn_stack_effect(insn)?;
    Some((pushes - pops, jt))
}

// ============================================================================
// Shared Multi-Module `FunctionTree` Linker Helpers (`reference.rs` & `codegen.rs`)
// ============================================================================

pub(crate) struct BundleModuleLinks {
    /// Execution order: `Framework` -> `Host` -> `Ordinary` & `App` (preserving `topo_order`).
    pub ordered_modules: Vec<ModuleId>,
    /// Map `(def_mod_id, def_binding_id) -> (bundle_local_slot, is_lexical)`.
    pub canonical_locals: BTreeMap<(ModuleId, usize), (u16, bool)>,
    /// Optional AOT canonical binding redirects (e.g. `defineApp` -> `__pui_defineAppAot`, `tx` -> `__pui_txAot`).
    pub aot_redirects: BTreeMap<(ModuleId, usize), (ModuleId, usize)>,
    pub strip_compiled_components: bool,
    /// Namespace import bindings `(bundle_local_slot, target_module_id)` populated after module execution.
    pub namespace_inits: Vec<(u16, ModuleId)>,
}

impl BundleModuleLinks {
    /// Resolve any exported binding of `/__perceus_ui__/index.ts` (or `jsx-runtime.ts`) to its `bundle_fn` local slot!
    pub fn lookup_framework_export(
        &self,
        prog: &LinkedProgram,
        export_name: &str,
    ) -> Result<u16, String> {
        let rt_mod_id = prog
            .runtime_index_module
            .ok_or_else(|| "missing /__perceus_ui__/index.ts in module graph".to_owned())?;
        self.lookup_module_export(prog, rt_mod_id, export_name)
    }

    pub fn lookup_module_export(
        &self,
        prog: &LinkedProgram,
        mod_id: ModuleId,
        export_name: &str,
    ) -> Result<u16, String> {
        if let Some(&canon) = prog.modules[mod_id]
            .export_to_canonical_binding
            .get(export_name)
            && let Some(&(loc, _)) = self.canonical_locals.get(&canon)
        {
            return Ok(loc);
        }
        Err(format!(
            "module export `{export_name}` not found in linked bundle locals (module {})",
            prog.modules[mod_id].logical_path
        ))
    }

    pub fn lookup_binding_local(
        &self,
        mod_id: ModuleId,
        binding_id: usize,
    ) -> Result<(u16, bool), String> {
        self.canonical_locals
            .get(&(mod_id, binding_id))
            .copied()
            .ok_or_else(|| format!("missing bundle local for module {mod_id} binding {binding_id}"))
    }
}

const AOT_CORE_KERNEL_MODULES: &[&str] = &[
    "/__perceus_ui__/kernel/constants.ts",
    "/__perceus_ui__/kernel/slots.ts",
    "/__perceus_ui__/kernel/host_ops.ts",
    "/__perceus_ui__/kernel/queue.ts",
    "/__perceus_ui__/kernel/lists.ts",
    "/__perceus_ui__/kernel/timers_subs.ts",
    "/__perceus_ui__/kernel/aot.ts",
];

fn model_type_uses_shared(ty: &ModelType) -> bool {
    match ty {
        ModelType::Shared => true,
        ModelType::Array(inner) | ModelType::Nullable(inner) => model_type_uses_shared(inner),
        _ => false,
    }
}

fn layout_uses_shared(layout: &ModelLayout) -> bool {
    layout
        .root_type
        .as_ref()
        .is_some_and(model_type_uses_shared)
        || layout
            .structs
            .iter()
            .any(|s| s.fields.iter().any(|f| model_type_uses_shared(&f.ty)))
}

fn live_root_closures_and_jsx_for_module(
    prog: &LinkedProgram,
    mid: ModuleId,
    stripped_fns: &BTreeSet<(ModuleId, FunctionId)>,
) -> (BTreeSet<u16>, bool) {
    let tree = &prog.modules[mid].tree;
    if tree.functions.is_empty() {
        return (BTreeSet::new(), false);
    }

    let mut live_fids = BTreeSet::new();
    let mut stack = vec![0usize];
    while let Some(fid) = stack.pop() {
        if fid >= tree.functions.len() || !live_fids.insert(fid) {
            continue;
        }
        if stripped_fns.contains(&(mid, fid)) {
            continue;
        }
        for c in &tree.functions[fid].constants {
            if let IrConstant::Child(cfid) = *c {
                stack.push(cfid);
            }
        }
    }

    let has_live_jsx = tree.jsx_views.iter().any(|n| {
        live_fids.contains(&n.owner_function) && !stripped_fns.contains(&(mid, n.owner_function))
    });

    let resolve_to_root_cv = |mut fid: usize, mut cv_idx: u16| -> Option<u16> {
        while fid != 0 {
            let cv = tree
                .functions
                .get(fid)?
                .closure_variables
                .get(usize::from(cv_idx))?;
            let p_fid = tree.functions[fid].parent?.function;
            match cv.source {
                ClosureSource::ParentClosure(p_cv) => {
                    fid = p_fid;
                    cv_idx = p_cv;
                }
                _ => return None,
            }
        }
        Some(cv_idx)
    };

    let mut live_root_cvs = BTreeSet::new();
    for &fid in &live_fids {
        if stripped_fns.contains(&(mid, fid)) {
            continue;
        }
        for sop in &tree.functions[fid].ops {
            if let IrOp::Bytecode(
                Instruction::GetVarRef(c)
                | Instruction::GetVarRefCheck(c)
                | Instruction::PutVarRef(c)
                | Instruction::SetVarRef(c)
                | Instruction::PutVarRefCheck(c),
            ) = sop.op
                && let Some(rcv) = resolve_to_root_cv(fid, c)
            {
                live_root_cvs.insert(rcv);
            }
        }
    }

    (live_root_cvs, has_live_jsx)
}

type AotModulePlan = (
    BTreeSet<ModuleId>,
    BTreeMap<(ModuleId, usize), (ModuleId, usize)>,
);

fn compute_aot_module_plan(
    prog: &LinkedProgram,
    aot_ctx: Option<(&ModelLayout, &ProgramStyles, bool, bool)>,
) -> AotModulePlan {
    let mut stripped_fns = BTreeSet::new();
    for c in &prog.components {
        if matches!(c.role, ModuleRole::App | ModuleRole::Framework) {
            stripped_fns.insert((c.module_id, c.fn_id));
        }
    }

    // Check whether any non-Framework module imports `/__perceus_ui__/test.ts` (`run` / `mountTest` / `replay`)
    let mut uses_test_pkg = false;
    for (mid, m) in prog.modules.iter().enumerate() {
        if m.role == ModuleRole::Framework {
            continue;
        }
        let (live_cvs, _) = live_root_closures_and_jsx_for_module(prog, mid, &stripped_fns);
        for cv in live_cvs {
            if let Some(&(tmid, _)) = m.closure_to_canonical_binding.get(&cv)
                && prog.modules[tmid].logical_path == "/__perceus_ui__/test.ts"
            {
                uses_test_pkg = true;
                break;
            }
        }
    }

    let all_txs_zero_extra_args = prog.txs.iter().all(|t| {
        prog.modules[t.module_id]
            .tree
            .functions
            .get(t.body_fn_id)
            .is_none_or(|f| f.parameters.len() <= 1)
    });

    let mut redirects = BTreeMap::new();
    if !uses_test_pkg && let Some(rt_idx) = prog.runtime_index_module {
        let exp = &prog.modules[rt_idx].export_to_canonical_binding;
        if let (Some(&orig), Some(&aot)) = (exp.get("defineApp"), exp.get("__pui_defineAppAot")) {
            redirects.insert(orig, aot);
        }
        let tx_target_name = if all_txs_zero_extra_args {
            "__pui_txAot0"
        } else {
            "__pui_txAot"
        };
        if let (Some(&orig), Some(&aot)) = (exp.get("tx"), exp.get(tx_target_name)) {
            redirects.insert(orig, aot);
        }
    }

    let has_subs = prog
        .app
        .as_ref()
        .is_some_and(|a| a.subscriptions_sym.is_some());
    let has_migrate = prog.app.as_ref().is_some_and(|a| {
        prog.modules[a.module_id]
            .tree
            .functions
            .first()
            .is_some_and(|f| {
                f.string_constants
                    .contains_key(&JsString::from_static("migrate"))
            })
    });
    let needs_cmd_buf = uses_test_pkg || aot_ctx.is_some_and(|(_, _, cb, _)| cb);
    let needs_copy_fallback = aot_ctx.is_some_and(|(_, _, _, cf)| cf);
    let mut needs_ports = uses_test_pkg
        || !prog.ports.is_empty()
        || prog
            .txs
            .iter()
            .any(|t| crate::engine::compiler::ui::tx::tx_has_fx_param(prog, t));
    let mut needs_input = uses_test_pkg || prog.has_theme_module;
    let mut needs_codecs = uses_test_pkg
        || !prog.buffers.is_empty()
        || has_migrate
        || needs_copy_fallback
        || aot_ctx.is_some_and(|(lay, sty, _, _)| {
            layout_uses_shared(lay)
                || sty
                    .node_classes
                    .values()
                    .any(|c| matches!(c, CompiledClassAttr::DynamicExpr { .. }))
        });
    let has_custom_child_components = prog.reachable_components.len() > 1;

    // Inspect non-Framework modules and reachable Framework component modules (`nav.tsx`/`kit.tsx`)
    // BEFORE stripping component bodies so interactive JSX props, `sub.*` calls, and `codecs.ts`
    // intrinsics (`select`/`encode`/`clone`/`share`/`pack`) pull in their kernel module on demand!
    let reachable_comp_mods: BTreeSet<ModuleId> = prog
        .reachable_components
        .iter()
        .filter_map(|&cid| prog.components.get(cid).map(|c| c.module_id))
        .collect();
    let empty_stripped = BTreeSet::new();
    for (mid, m) in prog.modules.iter().enumerate() {
        if m.role == ModuleRole::Framework && !reachable_comp_mods.contains(&mid) {
            continue;
        }
        for node in &m.tree.jsx_views {
            if matches!(
                node.tag.as_deref(),
                Some("TextInput" | "Scroll" | "FocusScope" | "__pui_FocusRegion")
            ) {
                needs_input = true;
            }
            for attr in &node.attributes {
                if let FrontEndJsxAttr::Named { name, .. } = attr
                    && (name.starts_with("on")
                        || matches!(
                            name.as_str(),
                            "focusable" | "autoFocus" | "hitRect" | "debugName" | "testId"
                        ))
                {
                    needs_input = true;
                }
            }
        }
        if has_subs && m.role != ModuleRole::Framework {
            let btn_s = JsString::from_static("button");
            let lst_s = JsString::from_static("listen");
            let tsk_s = JsString::from_static("task");
            for f in &m.tree.functions {
                if f.string_constants.contains_key(&btn_s) {
                    needs_input = true;
                }
                if f.string_constants.contains_key(&lst_s)
                    || f.string_constants.contains_key(&tsk_s)
                {
                    needs_ports = true;
                }
            }
        }
        let (all_cvs, _) = live_root_closures_and_jsx_for_module(prog, mid, &empty_stripped);
        for cv in all_cvs {
            if let Some(&(tmid, tbid)) = m.closure_to_canonical_binding.get(&cv) {
                match prog.modules[tmid].logical_path.as_str() {
                    "/__perceus_ui__/kernel/ports.ts" => needs_ports = true,
                    "/__perceus_ui__/kernel/input.ts" | "/__perceus_ui__/kernel/node_tree.ts" => {
                        needs_input = true;
                    }
                    "/__perceus_ui__/kernel/codecs.ts" => {
                        let bname = prog.modules[tmid]
                            .tree
                            .module
                            .as_ref()
                            .and_then(|im| im.bindings.get(tbid))
                            .map(|b| prog.modules[tmid].tree.names.name(b.name))
                            .unwrap_or("");
                        // Pure `class={cx(...)}` on intrinsic elements is precompiled at build time;
                        // any other `codecs.ts` helper (or `cx` when custom child components exist) keeps `codecs.ts`.
                        if bname != "cx" || has_custom_child_components {
                            needs_codecs = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let needs_node_tree = needs_input || uses_test_pkg;
    let mut included = BTreeSet::new();
    let mut worklist = Vec::new();
    for (mid, m) in prog.modules.iter().enumerate() {
        let lpath = m.logical_path.as_str();
        let force_opt = (needs_ports && lpath == "/__perceus_ui__/kernel/ports.ts")
            || (needs_input && lpath == "/__perceus_ui__/kernel/input.ts")
            || (needs_node_tree && lpath == "/__perceus_ui__/kernel/node_tree.ts")
            || (needs_cmd_buf && lpath == "/__perceus_ui__/kernel/cmd_buf.ts")
            || (needs_codecs && lpath == "/__perceus_ui__/kernel/codecs.ts")
            || (needs_copy_fallback && lpath == "/__perceus_ui__/kernel/runtime.ts");
        if (m.role != ModuleRole::Framework
            || AOT_CORE_KERNEL_MODULES.contains(&lpath)
            || force_opt)
            && included.insert(mid)
        {
            worklist.push(mid);
        }
    }
    for &cid in &prog.reachable_components {
        if let Some(c) = prog.components.get(cid)
            && included.insert(c.module_id)
        {
            worklist.push(c.module_id);
        }
    }

    while let Some(mid) = worklist.pop() {
        let is_app = prog.modules[mid].role == ModuleRole::App;
        let (live_cvs, has_live_jsx) =
            live_root_closures_and_jsx_for_module(prog, mid, &stripped_fns);
        if has_live_jsx
            && let Some(jsx_mid) = prog.jsx_runtime_module
            && included.insert(jsx_mid)
        {
            worklist.push(jsx_mid);
        }
        for cv in live_cvs {
            if let Some(mut canon) = prog.modules[mid]
                .closure_to_canonical_binding
                .get(&cv)
                .copied()
            {
                if is_app && let Some(&redir) = redirects.get(&canon) {
                    canon = redir;
                }
                let tmid = canon.0;
                let tpath = prog.modules[tmid].logical_path.as_str();
                if prog.modules[tmid].role == ModuleRole::Framework
                    && !matches!(
                        tpath,
                        "/__perceus_ui__/types.ts"
                            | "/__perceus_ui__/index.ts"
                            | "/__perceus_ui__/kernel/index.ts"
                    )
                    && included.insert(tmid)
                {
                    worklist.push(tmid);
                }
            }
        }
    }

    (included, redirects)
}

pub(crate) fn allocate_canonical_module_locals(
    prog: &LinkedProgram,
    linker: &mut ModuleIrLinker,
) -> Result<BundleModuleLinks, String> {
    allocate_canonical_module_locals_for_mode(prog, None, linker, false)
}

pub(crate) fn allocate_canonical_module_locals_for_mode(
    prog: &LinkedProgram,
    aot_ctx: Option<(&ModelLayout, &ProgramStyles, bool, bool)>,
    linker: &mut ModuleIrLinker,
    is_aot: bool,
) -> Result<BundleModuleLinks, String> {
    let (aot_included, aot_redirects) = if is_aot {
        let (inc, red) = compute_aot_module_plan(prog, aot_ctx);
        (Some(inc), red)
    } else {
        (None, BTreeMap::new())
    };
    let is_mod_linked =
        |mid: ModuleId| -> bool { aot_included.as_ref().is_none_or(|inc| inc.contains(&mid)) };

    let mut all_modules = Vec::with_capacity(prog.topo_order.len());
    let mut ordered_modules = Vec::with_capacity(prog.topo_order.len());
    for &mid in &prog.topo_order {
        if prog.modules[mid].role == ModuleRole::Framework {
            all_modules.push(mid);
            if is_mod_linked(mid) {
                ordered_modules.push(mid);
            }
        }
    }
    for &mid in &prog.topo_order {
        if prog.modules[mid].role == ModuleRole::Host {
            all_modules.push(mid);
            if is_mod_linked(mid) {
                ordered_modules.push(mid);
            }
        }
    }
    for &mid in &prog.topo_order {
        if !matches!(
            prog.modules[mid].role,
            ModuleRole::Framework | ModuleRole::Host
        ) {
            all_modules.push(mid);
            if is_mod_linked(mid) {
                ordered_modules.push(mid);
            }
        }
    }

    let mut canonical_locals: BTreeMap<(ModuleId, usize), (u16, bool)> = BTreeMap::new();
    let mut lexical_to_init: Vec<u16> = Vec::new();
    let mut namespace_inits: Vec<(u16, ModuleId)> = Vec::new();
    let mut unlinked_dummy_loc: Option<u16> = None;

    // Allocate one `bundle_fn` local for every declared binding of linked modules, and share a single
    // dummy local across all unlinked `Framework` module bindings so `__pui_bundle` carries zero bloat!
    for &mid in &all_modules {
        let linked = is_mod_linked(mid);
        let m = &prog.modules[mid];
        if let Some(ir_mod) = m.tree.module.as_ref() {
            for (bid, b) in ir_mod.bindings.iter().enumerate() {
                if b.import.is_some() || b.is_import_meta || b.declaration.is_none() {
                    continue;
                }
                if canonical_locals.contains_key(&(mid, bid)) {
                    continue;
                }
                if !linked {
                    let dummy = match unlinked_dummy_loc {
                        Some(d) => d,
                        None => {
                            let d = linker.bundle.alloc_local(
                                None,
                                false,
                                false,
                                TsTypeHint::Unknown,
                            )?;
                            unlinked_dummy_loc = Some(d);
                            d
                        }
                    };
                    canonical_locals.insert((mid, bid), (dummy, false));
                    continue;
                }
                let (mut is_lexical, is_const) = match b.declaration {
                    Some(crate::engine::compiler::module::ModuleDeclarationOrigin::Lexical {
                        is_const,
                    }) => (true, is_const),
                    _ => (false, false),
                };
                if is_aot && m.role == ModuleRole::Framework {
                    is_lexical = false;
                }
                let bname = m.tree.names.name(b.name);
                let dbg_name = format!("__m{mid}_{bname}");
                let loc = linker.bundle.alloc_local(
                    if is_aot { None } else { Some(&dbg_name) },
                    is_lexical,
                    is_const,
                    TsTypeHint::Unknown,
                )?;
                if is_lexical {
                    lexical_to_init.push(loc);
                }
                canonical_locals.insert((mid, bid), (loc, is_lexical));
            }
        }
    }

    for &mid in &all_modules {
        let m = &prog.modules[mid];
        let root_fn = &m.tree.functions[0];
        for (cv_i, cv) in root_fn.closure_variables.iter().enumerate() {
            if matches!(
                cv.source,
                ClosureSource::Global | ClosureSource::GlobalDeclaration
            ) {
                continue;
            }
            let key = m
                .closure_to_canonical_binding
                .get(&(cv_i as u16))
                .copied()
                .unwrap_or((mid, cv_i));
            let ns_target = match m.closure_to_symbol.get(&(cv_i as u16)) {
                Some(crate::engine::compiler::ui::module_graph::ResolvedSymbol::Namespace(
                    tmod,
                )) => Some(*tmod),
                _ => None,
            };
            let target_linked = is_mod_linked(key.0);
            if let std::collections::btree_map::Entry::Vacant(e) = canonical_locals.entry(key) {
                let cname =
                    closure_name_string(root_fn, cv.name).unwrap_or_else(|| format!("cv{cv_i}"));
                let dbg_name = format!("__m{}_{cname}", key.0);
                let is_lex = cv.is_lexical && target_linked && ns_target.is_none();
                let loc = linker.bundle.alloc_local(
                    if is_aot { None } else { Some(&dbg_name) },
                    is_lex,
                    cv.is_const && ns_target.is_none(),
                    TsTypeHint::Unknown,
                )?;
                if is_lex {
                    lexical_to_init.push(loc);
                }
                if let Some(tmod) = ns_target {
                    namespace_inits.push((loc, tmod));
                }
                e.insert((loc, is_lex));
            }
        }
    }

    for loc in lexical_to_init {
        linker.bundle.emit(Instruction::SetLocalUninitialized(loc));
    }
    for &(ns_loc, _) in &namespace_inits {
        linker.bundle.emit(Instruction::Object);
        linker.bundle.emit(Instruction::PutLocal(ns_loc));
    }

    Ok(BundleModuleLinks {
        ordered_modules,
        canonical_locals,
        aot_redirects,
        strip_compiled_components: is_aot,
        namespace_inits,
    })
}

/// Populate namespace import objects (`import * as ns from "..."` and rewritten literal `import("...")`)
/// with each target module's canonical exported bindings after module bodies have initialized.
pub(crate) fn populate_namespace_objects(
    prog: &LinkedProgram,
    links: &BundleModuleLinks,
    linker: &mut ModuleIrLinker,
) -> Result<(), String> {
    for &(ns_loc, tmod) in &links.namespace_inits {
        let Some(target) = prog.modules.get(tmod) else {
            continue;
        };
        for (exp_name, &canon) in &target.export_to_canonical_binding {
            if let Some(&(exp_loc, _)) = links.canonical_locals.get(&canon) {
                linker.bundle.emit(Instruction::GetLocal(ns_loc));
                linker.bundle.emit(Instruction::GetLocal(exp_loc));
                linker.bundle.put_field(exp_name)?;
            }
        }
    }
    Ok(())
}

/// Emit `globalThis.__pui_compiled_schema`, `globalThis.__pui_aot_compiled`,
/// `globalThis.__pui_style_map`, and `globalThis.ui?.__styleId?.(...)` pre-seeding (`0..N`)
/// directly into `linker.bundle` before module bodies execute!
pub(crate) fn emit_bundle_global_preseed(
    linker: &mut ModuleIrLinker,
    schema_hash: &str,
    is_aot: bool,
    styles: &ProgramStyles,
) -> Result<(), String> {
    let gt_cv = linker.ensure_global("globalThis")?;

    // `globalThis.__pui_compiled_schema = schema_hash;`
    linker.bundle.emit(Instruction::GetVar(gt_cv));
    linker.bundle.push_str(schema_hash)?;
    linker.bundle.put_field("__pui_compiled_schema")?;

    // `globalThis.__pui_aot_compiled = is_aot;`
    linker.bundle.emit(Instruction::GetVar(gt_cv));
    linker.bundle.push_bool(is_aot);
    linker.bundle.put_field("__pui_aot_compiled")?;

    // Only emit `globalThis.__pui_style_map` in Reference mode or when at least one dynamic string
    // `class={...}` expression requires runtime `__pui_styleId(...)` lookup!
    let needs_runtime_style_map = !is_aot
        || styles
            .node_classes
            .values()
            .any(|c| matches!(c, CompiledClassAttr::DynamicExpr { .. }));
    if needs_runtime_style_map {
        linker.bundle.emit(Instruction::GetVar(gt_cv));
        linker.bundle.emit(Instruction::Object);
        for (cls, sid) in &styles.style_map_entries {
            linker.bundle.push_i32(*sid);
            linker.bundle.define_field(cls)?;
        }
        linker.bundle.put_field("__pui_style_map")?;
    }

    // Emit `globalThis.__pui_style_transitions = [maskLo0, maskHi0, durEase0, delay0, ...]`
    // whenever any numbered style record carries an active `transition-*` (`dur_ms > 0`).
    if styles.has_active_transitions() {
        let mut words: Vec<i32> = Vec::with_capacity(styles.style_transitions.len() * 4);
        for tr_opt in &styles.style_transitions {
            if let Some(tr) = tr_opt
                && tr.dur_ms > 0
            {
                let lo = (tr.mask & 0xFFFF_FFFF) as u32 as i32;
                let hi = ((tr.mask >> 32) & 0xFFFF_FFFF) as u32 as i32;
                let dur_ease = i32::from(tr.dur_ms) | (i32::from(tr.easing) << 16);
                let delay = i32::from(tr.delay_ms);
                words.extend_from_slice(&[lo, hi, dur_ease, delay]);
            } else {
                words.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
        let arr_loc =
            linker
                .bundle
                .alloc_local(Some("__tr_tbl"), false, false, TsTypeHint::Unknown)?;
        linker.bundle.emit(Instruction::ArrayFrom(0));
        linker.bundle.emit(Instruction::PutLocal(arr_loc));
        for (idx, &w) in words.iter().enumerate() {
            linker.bundle.emit(Instruction::GetLocal(arr_loc));
            linker.bundle.push_i32(idx as i32);
            linker.bundle.push_i32(w);
            linker.bundle.emit(Instruction::PutArrayEl);
        }
        linker.bundle.emit(Instruction::GetVar(gt_cv));
        linker.bundle.emit(Instruction::GetLocal(arr_loc));
        linker.bundle.put_field("__pui_style_transitions")?;
    }

    // Pre-seed `if (globalThis.ui && typeof globalThis.ui.__styleId === "function") { ui.__styleId(repr_0); ... }`
    if !styles.ordered_representatives.is_empty() {
        let skip_preseed = linker.bundle.new_label();
        let ui_loc =
            linker
                .bundle
                .alloc_local(Some("__ui_pre"), false, false, TsTypeHint::Unknown)?;
        linker.bundle.emit(Instruction::GetVar(gt_cv));
        linker.bundle.get_field("ui")?;
        linker.bundle.emit(Instruction::SetLocal(ui_loc));
        linker.bundle.emit(Instruction::IsUndefinedOrNull);
        linker.bundle.emit_jump(
            crate::engine::compiler::ui::emitter::JumpOp::IfTrue,
            skip_preseed,
        );

        linker.bundle.emit(Instruction::GetLocal(ui_loc));
        linker.bundle.get_field("__styleId")?;
        linker.bundle.emit(Instruction::TypeOf);
        linker.bundle.push_str("function")?;
        linker.bundle.emit(Instruction::StrictEq);
        linker.bundle.emit_jump(
            crate::engine::compiler::ui::emitter::JumpOp::IfFalse,
            skip_preseed,
        );

        for repr in &styles.ordered_representatives {
            if repr.is_empty() {
                continue;
            }
            linker.bundle.emit(Instruction::GetLocal(ui_loc));
            linker.bundle.get_field2("__styleId")?;
            linker.bundle.push_str(repr)?;
            linker.bundle.emit(Instruction::CallMethod(1));
            linker.bundle.emit(Instruction::Drop);
        }
        linker.bundle.bind_label(skip_preseed)?;
    }

    Ok(())
}

/// Ensure every `.tsx` module in `prog` has a module-root `ClosureVariable` pointing to
/// `/__perceus_ui__/jsx-runtime.ts`'s `jsx` export and expand all `IrOp::UiJsx` nodes in place,
/// then lower every module `FunctionTree` into `PreparedLinkModule`s!
pub(crate) fn expand_jsx_and_prepare_modules(
    prog: &mut LinkedProgram,
    links: &BundleModuleLinks,
    reparse_from_raw: bool,
    extra_closures: Option<&BTreeMap<ModuleId, BTreeMap<u16, ModuleClosureTarget>>>,
) -> Result<Vec<PreparedLinkModule>, String> {
    let jsx_rt_mid = prog
        .jsx_runtime_module
        .ok_or_else(|| "missing /__perceus_ui__/jsx-runtime.ts".to_owned())?;
    let jsx_bundle_local = links.lookup_module_export(prog, jsx_rt_mid, "jsx")?;

    let mut prepared = Vec::with_capacity(links.ordered_modules.len());
    for &mid in &links.ordered_modules {
        let role = prog.modules[mid].role;
        let logical_path = prog.modules[mid].logical_path.clone();
        let mut tree = if reparse_from_raw {
            parse_and_resolve_ui_module_owned(&prog.modules[mid].raw_source, &logical_path)
                .map_err(|e| e.to_string())?
        } else {
            take_or_reparse_module_tree(&mut prog.modules[mid])?
        };

        // In Optimized AOT mode, strip dead VNode JSX bodies of compiled `App` and `Framework`
        // components so zero Reference VNode creation code or dead child render closures are emitted!
        if links.strip_compiled_components
            && matches!(role, ModuleRole::App | ModuleRole::Framework)
        {
            let mut stripped_fids = BTreeSet::new();
            for c in &prog.components {
                if c.module_id == mid && c.fn_id < tree.functions.len() {
                    stripped_fids.insert(c.fn_id);
                    let f = &mut tree.functions[c.fn_id];
                    f.ops = vec![
                        crate::engine::compiler::model::ir::SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Undefined),
                            pc_site: None,
                        },
                        crate::engine::compiler::model::ir::SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Return),
                            pc_site: None,
                        },
                    ];
                    f.constants.clear();
                    f.string_constants.clear();
                    f.closure_variables.clear();
                    f.parameter_scope = None;
                    f.parameter_argument_locals.clear();
                    f.parameter_pattern_bindings.clear();
                    f.pattern_parameter_initialization = false;
                    f.parameter_default_sources.clear();
                    f.synthetic_parameter_arguments_local = None;
                    f.arg_eval_variable_object_local = None;
                }
            }
            if !stripped_fids.is_empty() && !tree.jsx_views.is_empty() {
                let mut live_fids = BTreeSet::new();
                let mut stack = vec![0usize];
                while let Some(fid) = stack.pop() {
                    if fid >= tree.functions.len() || !live_fids.insert(fid) {
                        continue;
                    }
                    for c in &tree.functions[fid].constants {
                        if let IrConstant::Child(cfid) = *c {
                            stack.push(cfid);
                        }
                    }
                }
                let any_live_jsx = tree.jsx_views.iter().any(|n| {
                    live_fids.contains(&n.owner_function)
                        && !stripped_fids.contains(&n.owner_function)
                });
                if !any_live_jsx {
                    tree.jsx_views.clear();
                }
            }
        }

        let mut closure_targets: Vec<ModuleClosureTarget> =
            Vec::with_capacity(tree.functions[0].closure_variables.len() + 1);
        for (cv_i, cv) in tree.functions[0].closure_variables.iter().enumerate() {
            if !reparse_from_raw
                && let Some(mod_extra) = extra_closures.and_then(|ec| ec.get(&mid))
                && let Some(target) = mod_extra.get(&(cv_i as u16))
            {
                closure_targets.push(target.clone());
            } else if matches!(
                cv.source,
                ClosureSource::Global | ClosureSource::GlobalDeclaration
            ) {
                let gname = closure_name_string(&tree.functions[0], cv.name)
                    .ok_or_else(|| format!("unnamed global closure in {logical_path}"))?;
                closure_targets.push(ModuleClosureTarget::Global(gname));
            } else {
                let mut key = prog.modules[mid]
                    .closure_to_canonical_binding
                    .get(&(cv_i as u16))
                    .copied()
                    .unwrap_or((mid, cv_i));
                if role == ModuleRole::App
                    && let Some(&redir) = links.aot_redirects.get(&key)
                {
                    key = redir;
                }
                let &(loc, is_lex) = links
                    .canonical_locals
                    .get(&key)
                    .ok_or_else(|| format!("unmapped closure {cv_i} in {logical_path}"))?;
                closure_targets.push(ModuleClosureTarget::BundleLocal {
                    local: loc,
                    is_lexical: is_lex,
                });
            }
        }

        if !tree.jsx_views.is_empty() {
            let jsx_name_c =
                ensure_ir_string_const(&mut tree.functions[0], JsString::from_static("__pui_jsx"))
                    .map_err(|e| e.to_string())?;
            let root_jsx_cv = u16::try_from(tree.functions[0].closure_variables.len())
                .map_err(|_| "module closure overflow".to_owned())?;
            tree.functions[0].closure_variables.push(ClosureVariable {
                source: ClosureSource::ModuleImport,
                name: ClosureVariableName::Constant(jsx_name_c),
                is_lexical: false,
                is_const: true,
                kind: ClosureVariableKind::Normal,
            });
            closure_targets.push(ModuleClosureTarget::BundleLocal {
                local: jsx_bundle_local,
                is_lexical: false,
            });
            expand_jsx_to_runtime_calls_in_tree(&mut tree, root_jsx_cv)
                .map_err(|e| e.to_string())?;
        }

        let strip_all_debug = links.strip_compiled_components && role == ModuleRole::Framework;
        let strip_line_debug = links.strip_compiled_components
            && matches!(role, ModuleRole::Framework | ModuleRole::App);
        if strip_all_debug {
            for func in &mut tree.functions {
                func.function_name = None;
                for cv in &mut func.closure_variables {
                    if !matches!(
                        cv.source,
                        ClosureSource::Global
                            | ClosureSource::GlobalDeclaration
                            | ClosureSource::ParentGlobal(_)
                    ) {
                        cv.is_lexical = false;
                        cv.name = ClosureVariableName::None;
                    }
                }
                for sop in &mut func.ops {
                    sop.op = match sop.op {
                        IrOp::Bytecode(
                            Instruction::SetName(_) | Instruction::SetLocalUninitialized(_),
                        ) => IrOp::UiMark(0),
                        IrOp::Bytecode(Instruction::GetLocalCheck(l)) => {
                            IrOp::Bytecode(Instruction::GetLocal(l))
                        }
                        IrOp::Bytecode(
                            Instruction::PutLocalCheck(l) | Instruction::InitializeLocal(l),
                        ) => IrOp::Bytecode(Instruction::PutLocal(l)),
                        IrOp::Bytecode(Instruction::SetLocalCheck(l)) => {
                            IrOp::Bytecode(Instruction::SetLocal(l))
                        }
                        IrOp::Bytecode(Instruction::GetVarRefCheck(c)) => {
                            IrOp::Bytecode(Instruction::GetVarRef(c))
                        }
                        IrOp::Bytecode(
                            Instruction::PutVarRefCheck(c) | Instruction::InitializeVarRef(c),
                        ) => IrOp::Bytecode(Instruction::PutVarRef(c)),
                        _ => continue,
                    };
                }
            }
        } else if strip_line_debug {
            for func in &mut tree.functions {
                for cv in &mut func.closure_variables {
                    if !cv.is_lexical
                        && !cv.is_const
                        && !matches!(
                            cv.source,
                            ClosureSource::Global
                                | ClosureSource::GlobalDeclaration
                                | ClosureSource::ParentGlobal(_)
                        )
                    {
                        cv.name = ClosureVariableName::None;
                    }
                }
            }
        }
        let lowered_root =
            lower_ui_module_tree_with_debug(tree, strip_all_debug).map_err(|e| e.to_string())?;
        prepared.push(PreparedLinkModule {
            logical_path,
            lowered_root,
            closure_targets,
        });
    }

    Ok(prepared)
}

pub(in crate::engine::compiler) fn take_or_reparse_module_tree(
    m: &mut crate::engine::compiler::ui::module_graph::LinkedModule,
) -> Result<crate::engine::compiler::model::ir::function::FunctionTree<'static>, String> {
    if m.tree.functions.is_empty() {
        return parse_and_resolve_ui_module_owned(&m.raw_source, &m.logical_path)
            .map_err(|e| e.to_string());
    }
    let placeholder =
        parse_and_resolve_ui_module_owned("", &m.logical_path).map_err(|e| e.to_string())?;
    let mut taken = core::mem::replace(&mut m.tree, placeholder);
    // Mark placeholder empty so a subsequent fallback re-parses `m.raw_source` cleanly if ever needed
    m.tree.functions.clear();
    if taken.functions.is_empty() {
        taken = parse_and_resolve_ui_module_owned(&m.raw_source, &m.logical_path)
            .map_err(|e| e.to_string())?;
    }
    Ok(taken)
}

/// Check `allowed_capabilities` (`PUI620` rule of meaning).
pub(crate) fn check_allowed_capabilities(
    prog: &mut LinkedProgram,
    summaries: &ProgramSummaries,
    allowed_capabilities: Option<&BTreeSet<String>>,
    strict_mode: bool,
) {
    let Some(allowed) = allowed_capabilities else {
        return;
    };
    for p in &prog.ports {
        if summaries.required_capabilities.contains(&p.capability)
            && !allowed.contains(&p.capability)
        {
            let sp = prog.span_of(p.module_id, p.span);
            prog.diagnostics.push(UiDiagnostic::for_code(
                "PUI620",
                strict_mode,
                sp,
                format!(
                    "Port `{}` requires capability `\"{}\"` which is not available on the target host.",
                    p.local_name, p.capability
                ),
                "Declare the capability in the host manifest or guard usage behind an allowed port.",
            ));
        }
    }
}

/// Build deterministic `manifest.json` (`version`, `schema`, `backend`, `strict`, `capabilities`, `transactions`).
#[must_use]
pub(crate) fn build_app_manifest_json(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    backend: &str,
    strict_mode: bool,
) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("{\"version\":1,\"schema\":\"");
    push_json_escaped(&mut out, &layout.schema_hash);
    out.push_str("\",\"backend\":\"");
    push_json_escaped(&mut out, backend);
    out.push_str("\",\"strict\":");
    out.push_str(if strict_mode { "true" } else { "false" });
    out.push_str(",\"capabilities\":[");
    for (i, cap) in summaries.required_capabilities.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        push_json_escaped(&mut out, cap);
        out.push('"');
    }
    out.push_str("],\"transactions\":[");
    for (i, tx) in prog.txs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        out.push_str(&tx.tx_id.to_string());
        out.push_str(",\"name\":\"");
        push_json_escaped(&mut out, &tx.local_name);
        out.push_str("\",\"key\":\"");
        push_json_escaped(&mut out, &tx.stable_key);
        out.push_str("\"}");
    }
    out.push_str("]}");
    out
}

// ============================================================================
// True Reference Backend (`Implementation §2.11`, `D17`)
// ============================================================================

/// Compile the linked UI program directly onto the **Reference Backend** (`packages/perceus-ui/src/kernel/runtime.ts`):
/// - Un-packed ordinary JS model deeply frozen (`PUI311` on any `Focus` mutation)
/// - Copy-on-write revocable `Draft` proxies (atomic rollback on throw; `PUI215` on post-tx access)
/// - Ordinary JS meaning for all speed-rule constructs (`.map`/`.filter`, `try`, closures, `fx.run`)
/// - Direct `FunctionTree` -> `ModuleIrLinker` -> `.oxc` compilation with **zero** TS-text round-trip!
pub(crate) fn compile_reference_bundle(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    styles: &ProgramStyles,
    strict_mode: bool,
    reparse_from_raw: bool,
) -> Option<AssembledUiArtifact> {
    if prog
        .diagnostics
        .iter()
        .any(|d| d.severity == UiSeverity::Error)
    {
        return None;
    }

    let mut linker = ModuleIrLinker::new();
    let links = allocate_canonical_module_locals(prog, &mut linker).ok()?;
    emit_bundle_global_preseed(&mut linker, &layout.schema_hash, false, styles).ok()?;
    let prepared = expand_jsx_and_prepare_modules(prog, &links, reparse_from_raw, None).ok()?;
    linker.link_modules(prepared).ok()?;
    populate_namespace_objects(prog, &links, &mut linker).ok()?;
    linker.bundle.emit(Instruction::Undefined);
    linker.bundle.emit(Instruction::Return);

    let entry_filename = prog
        .modules
        .get(prog.entry_module)
        .map_or("__pui_ref.tsx", |m| m.logical_path.as_str())
        .to_owned();
    let global_names = linker.global_names().to_vec();
    let bundle_fn = linker.bundle.finish(&entry_filename, None).ok()?;
    let (oxc_bytes, _raw_diags, _reports) = compile_bundle_fn_to_oxc(
        bundle_fn,
        &global_names,
        &entry_filename,
        None,
        false,
        false,
        false,
        &[],
    )
    .ok()?;

    let finding_count = prog
        .diagnostics
        .iter()
        .filter(|d| d.kind == crate::engine::compiler::ui::diag::UiDiagnosticKind::Finding)
        .count();

    let app_manifest_json =
        build_app_manifest_json(prog, layout, summaries, "reference", strict_mode);

    let transactions: Vec<TxReportEntry> = prog
        .txs
        .iter()
        .enumerate()
        .map(|(idx, tx)| {
            let writes = summaries
                .tx_plans
                .get(idx)
                .map(|p| {
                    let (mut u, c, _) = p.derive_write_sets();
                    u.extend(c);
                    u.into_iter().map(|path| path.display_name()).collect()
                })
                .unwrap_or_default();
            TxReportEntry {
                tx_id: tx.tx_id,
                name: tx.local_name.clone(),
                shapes_emitted: vec!["reference-cow-draft".to_owned()],
                write_paths: writes,
                flat_arg_slots: 0,
            }
        })
        .collect();

    let dirty_domains: Vec<DirtyDomainReport> = dirty
        .domains
        .iter()
        .map(|d| DirtyDomainReport {
            domain_id: d.domain_id,
            domain_name: d.domain_name.clone(),
            class_count: d.classes.len(),
            word_count: d.word_count,
            classes: d
                .classes
                .iter()
                .map(|c| DirtyClassReport {
                    bit_index: c.bit_index,
                    paths: c.paths.iter().map(|p| p.display_name()).collect(),
                    reader_count: c.reader_count,
                })
                .collect(),
        })
        .collect();

    let ir_summary = format!(
        "// Perceus-UI v1 Direct IR Bundle (backend: reference, strict: {strict_mode}, findings: {finding_count})\n// schema: {}\n// modules linked: {}\n// styles: {} numbered entries ({} bytes styles.json)\n",
        layout.schema_hash,
        links.ordered_modules.len(),
        styles.record_count,
        styles.styles_json.len(),
    );

    let build_report = UiBuildReport {
        schema_hash: layout.schema_hash.clone(),
        backend: "reference".to_owned(),
        strict: strict_mode,
        finding_count,
        transactions,
        copying_array_ops: summaries.copying_array_ops.clone(),
        share_pack_crossings: summaries.share_pack_crossings.clone(),
        ordinary_calls: summaries.ordinary_calls.clone(),
        split_functions: Vec::new(),
        dirty_domains,
        merged_dirty_classes: dirty.merged_classes.clone(),
        components: Vec::new(),
        style_count: styles.record_count,
        subscription_sites: usize::from(summaries.subscription_reader_id.is_some()),
        required_capabilities: summaries.required_capabilities.iter().cloned().collect(),
        oxc_bytes: oxc_bytes.len(),
        styles_bytes: styles.styles_json.len(),
        perceus_qualified_functions: 0,
    };

    Some(AssembledUiArtifact {
        oxc_bytes,
        generated_ts_debug: ir_summary,
        styles_json: styles.styles_json.clone(),
        app_manifest_json,
        build_report,
        perceus_reports: Vec::new(),
        view_plan: None,
        tx_plan_audits: Vec::new(),
    })
}

// ============================================================================
// Deterministic Random Perceus-UI Program & Tape Generator (Layer 3 Fuzzing)
// ============================================================================

/// One scripted frame interaction step in a generated differential test case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RandomUiStep {
    /// Press the node whose `debugName` equals this string.
    PressDebugName(String),
    /// Press the `i`-th mounted row button (`debugName = "row-item"`, falling back to `"btn-inc"` if out of range).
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

/// Generate a deterministic strict-dialect Perceus-UI `.tsx` program and multi-frame input tape
/// fuzzing BOTH data AND JSX structural grammar:
/// - multi-child `<Show>` (1–3 children, with/without multi-child `fallback`, with/without `keepAlive`),
/// - multi-child `<Match>` inside `<Switch>` (with/without `keepAlive`),
/// - multi-root `<Fragment>` (`<>...</>`) inside `<Show>`, child components, and `<For>` rows,
/// - nested control flow (`<Show>` inside `<Show>`, `<For>` inside `<Show>`, `<Show>` inside `<For>`),
/// - `<Portal>` overlays inside `<Show>` (verifying zero overlay residue on close),
/// - multi-page enter -> mutate -> back round-trips (verifying zero leaked nodes),
/// - `originX`/`originY`/`rotate`/`arcStart` dynamic `style={{ ... }}` properties,
/// - enumerable template-literal `` class={`... ${cond ? "a" : "b"}`} `` alongside `cx(...)`,
/// - keyed `<For>` inserts, removals, O(1) row patches, and `swap` reorders.
#[must_use]
pub fn generate_random_ui_case(seed: u64) -> RandomUiCase {
    let mut rng = SplitMix64::new(seed);
    let init_count = (rng.range(20) as i32) - 5;
    let modes = ["\"alpha\"", "\"beta\"", "\"gamma\""];
    let init_mode = modes[rng.range(modes.len())];
    let init_flag = rng.next_bool();
    let init_level = (rng.range(10) + 1) as i32;
    let n_items = rng.range(4) + 1;

    // Structural grammar choices varied per seed
    let use_filter_where = rng.next_bool();
    let use_child_badge = rng.next_bool();
    let badge_fragment = rng.next_bool();
    let show_child_count = rng.range(3) + 1; // 1, 2, or 3 children inside `<Show>`
    let show_keep_alive = rng.next_bool();
    let show_fragment_fallback = rng.next_bool();
    let switch_multi_child = rng.next_bool();
    let switch_keep_alive = rng.next_bool();
    let for_fragment_row = rng.next_bool();
    let use_portal_modal = rng.next_bool();
    let use_template_class = rng.next_bool();
    let use_origin_style = rng.next_bool();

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
        if badge_fragment {
            "function Badge(props: { label: string; n: number; onBump: () => void }) {\n  return (\n    <>\n      <View class=\"flex flex-row items-center gap-1 p-1 rounded bg-slate-800\" debugName=\"btn-badge\" onPress={props.onBump}>\n        <Text class=\"text-xs text-white\">{`${props.label}:${props.n}`}</Text>\n      </View>\n      <Text class=\"text-xs text-cyan-400\">{`#${props.n}`}</Text>\n    </>\n  );\n}\n"
        } else {
            "function Badge(props: { label: string; n: number; onBump: () => void }) {\n  return (\n    <View class=\"flex flex-row items-center gap-1 p-1 rounded bg-slate-800\" debugName=\"btn-badge\" onPress={props.onBump}>\n      <Text class=\"text-xs text-white\">{`${props.label}:${props.n}`}</Text>\n    </View>\n  );\n}\n"
        }
    } else {
        ""
    };

    let badge_use = if use_child_badge {
        "<Badge label={m.title} n={m.sub.level} onBump={() => flipSub(m.sub)} />"
    } else {
        "<Text class=\"text-sm text-slate-200\">{`${m.title}:${m.sub.level}`}</Text>"
    };

    let row_class_expr = if use_template_class {
        "`flex flex-row items-center justify-between p-2 rounded ${props.item.active ? \"bg-emerald-700\" : \"bg-slate-700\"}`"
    } else {
        "cx(\"flex flex-row items-center justify-between p-2 rounded\", props.item.active ? \"bg-emerald-700\" : \"bg-slate-700\")"
    };

    let row_style_expr = if use_origin_style {
        "{ opacity: props.item.active ? 1 : 0.75, translateX: props.rank * 2, originX: -0.5, originY: 0.5, rotate: props.item.active ? 0 : 15 }"
    } else {
        "{ opacity: props.item.active ? 100 : 75, translateX: props.rank * 2 }"
    };

    let row_body = if for_fragment_row {
        format!(
            r#"    <>
      <View
        debugName="row-item"
        class={{{row_class_expr}}}
        style={{{row_style_expr}}}
        onPress={{() => toggleItem(props.item)}}
      >
        <Text class="text-sm font-bold text-white">{{`${{props.item.label}}#${{props.item.score}}`}}</Text>
        <Show when={{props.item.active}} fallback={{<Text class="text-xs text-slate-300">idle</Text>}}>
          <Text class="text-xs font-bold text-white">on</Text>
          <Text class="text-xs text-emerald-200">{{`+${{props.rank}}`}}</Text>
        </Show>
      </View>
      <Text class="text-xs text-slate-500">{{`row-sep-${{props.item.id}}`}}</Text>
    </>"#
        )
    } else {
        format!(
            r#"    <View
      debugName="row-item"
      class={{{row_class_expr}}}
      style={{{row_style_expr}}}
      onPress={{() => toggleItem(props.item)}}
    >
      <Text class="text-sm font-bold text-white">{{`${{props.item.label}}#${{props.item.score}}`}}</Text>
      <Show when={{props.item.active}} fallback={{<Text class="text-xs text-slate-300">idle</Text>}}>
        <Text class="text-xs font-bold text-white">on</Text>
      </Show>
    </View>"#
        )
    };

    let show_keep_attr = if show_keep_alive { " keepAlive" } else { "" };
    let show_fb_expr = if show_fragment_fallback {
        "<><Text class=\"text-xs text-slate-400\">sub-off</Text><Text class=\"text-xs text-slate-500\">muted</Text></>"
    } else {
        "<Text class=\"text-xs text-slate-400\">sub-off</Text>"
    };
    let show_children = match show_child_count {
        1 => "<Text class=\"text-xs text-emerald-300\">{`sub-on-${m.sub.level}`}</Text>",
        2 => {
            "<Text class=\"text-xs text-emerald-300\">{`sub-on-${m.sub.level}`}</Text>\n        <View class=\"p-1 bg-slate-800\"><Text class=\"text-xs text-white\">{`lvl:${m.sub.level}`}</Text></View>"
        }
        _ => {
            "<Text class=\"text-xs text-emerald-300\">{`sub-on-${m.sub.level}`}</Text>\n        <View class=\"p-1 bg-slate-800\"><Text class=\"text-xs text-white\">{`lvl:${m.sub.level}`}</Text></View>\n        <Show when={(m.sub.level % 2) === 0}><Text class=\"text-xs text-cyan-300\">even</Text><Text class=\"text-xs text-cyan-200\">pair</Text></Show>"
        }
    };

    let switch_keep_attr = if switch_keep_alive { " keepAlive" } else { "" };
    let switch_body = if switch_multi_child {
        r#"        <Match when={m.mode === "alpha"}>
          <Text class="text-xs text-cyan-300">ALPHA</Text>
          <View class="p-1 bg-cyan-900"><Text class="text-xs text-white">{`a:${m.count}`}</Text></View>
        </Match>
        <Match when={m.mode === "beta"}>
          <View class="p-1 bg-purple-800"><Text class="text-xs text-white">BETA</Text></View>
          <Text class="text-xs text-purple-300">BETA-2</Text>
          <Text class="text-xs text-purple-200">{`b:${m.sub.level}`}</Text>
        </Match>
        <Match when={m.mode === "gamma"}>
          <Text class="text-xs text-amber-300">GAMMA</Text>
          <Text class="text-xs text-amber-200">GAMMA-2</Text>
        </Match>"#
    } else {
        r#"        <Match when={m.mode === "alpha"}><Text class="text-xs text-cyan-300">ALPHA</Text></Match>
        <Match when={m.mode === "beta"}><View class="p-1 bg-purple-800"><Text class="text-xs text-white">BETA</Text></View></Match>
        <Match when={m.mode === "gamma"}><Text class="text-xs text-amber-300">GAMMA</Text></Match>"#
    };

    let portal_block = if use_portal_modal {
        r#"      <Show when={m.modalOpen}>
        <Portal>
          <View class="p-2 rounded bg-slate-950" debugName="portal-modal" onPress={() => toggleModal(m)}>
            <Text class="text-sm font-bold text-amber-300">{`modal:${m.count}`}</Text>
            <Text class="text-xs text-slate-300">tap-close</Text>
          </View>
        </Portal>
      </Show>"#
    } else {
        ""
    };

    let source_tsx = format!(
        r#"import {{
  defineApp, tx, cx, count, sum,
  View, Text, Show, Switch, Match, For, Portal,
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
  page: "main" | "detail";
  modalOpen: boolean;
  sub: SubState;
  items: Item[];
  undoLog: number[];
  nextId: number;
}}

function init(): Model {{
  return {{
    count: {init_count},
    title: "seed-{seed}",
    mode: {init_mode},
    page: "main",
    modalOpen: false,
    sub: {{ flag: {init_flag}, level: {init_level} }},
    items: [{items}],
    undoLog: [],
    nextId: {next_id},
  }};
}}

function calcBonus(m: Focus<Model>): number {{
  return Math.max(1, m.items.length + m.title.trim().length - m.sub.level);
}}

const canUndoLog = (m: Focus<Model>) => m.undoLog.length > 0 && m.title.includes("seed");

const inc = tx((d: Draft<Model>, delta: number) => {{
  d.undoLog.push(d.count);
  d.count = d.count + delta;
}});

const popUndo = tx((d: Draft<Model>) => {{
  const prev = d.undoLog.pop();
  if (prev !== undefined) {{
    d.count = prev;
  }}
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

const togglePage = tx((d: Draft<Model>) => {{
  d.page = d.page === "main" ? "detail" : "main";
}});

const toggleModal = tx((d: Draft<Model>) => {{
  d.modalOpen = !d.modalOpen;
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
      d.items.removeAt(i);
      return;
    }}
  }}
  if (d.items.length > 0) {{
    d.items.pop();
  }}
}});

const reorderItems = tx((d: Draft<Model>) => {{
  const n = d.items.length;
  for (let i = 0; i < (n >> 1); i++) {{
    d.items.swap(i, n - 1 - i);
  }}
}});

{badge_decl}
function ItemRow(props: {{ item: Focus<Item>; rank: number; onRemoveAll: () => void }}) {{
  return (
{row_body}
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
        <View class="p-2 rounded bg-blue-600" debugName="btn-inc" onPress={{() => inc(m, {step_delta} + calcBonus(m))}}><Text>+</Text></View>
        <View class="p-2 rounded bg-purple-600" debugName="btn-undo" onPress={{() => {{ if (canUndoLog(m)) popUndo(m); }}}}><Text>undo</Text></View>
        <View class="p-2 rounded bg-indigo-600" debugName="btn-mode" onPress={{() => cycleMode(m)}}><Text>mode</Text></View>
        <View class="p-2 rounded bg-teal-600" debugName="btn-sub" onPress={{() => flipSub(m.sub)}}><Text>sub</Text></View>
        <View class="p-2 rounded bg-green-600" debugName="btn-add" onPress={{() => addItem(m)}}><Text>add</Text></View>
        <View class="p-2 rounded bg-red-600" debugName="btn-rem" onPress={{() => pruneFirstInactive(m)}}><Text>rem</Text></View>
        <View class="p-2 rounded bg-amber-600" debugName="btn-rev" onPress={{() => reorderItems(m)}}><Text>rev</Text></View>
        <View class="p-2 rounded bg-cyan-700" debugName="btn-page" onPress={{() => togglePage(m)}}><Text>page</Text></View>
        <View class="p-2 rounded bg-slate-700" debugName="btn-modal" onPress={{() => toggleModal(m)}}><Text>modal</Text></View>
      </View>
      <Show when={{m.page === "main"}} fallback={{
        <>
          <View class="p-2 rounded bg-slate-800" debugName="detail-panel">
            <Text class="text-sm font-bold text-cyan-300">{{`detail:${{m.title}}`}}</Text>
          </View>
          <View class="p-1 bg-slate-700" debugName="btn-back" onPress={{() => togglePage(m)}}>
            <Text class="text-xs text-white">back</Text>
          </View>
        </>
      }}>
        <Switch{switch_keep_attr}>
{switch_body}
        </Switch>
        <Show when={{m.sub.flag}}{show_keep_attr} fallback={{{show_fb_expr}}}>
          {show_children}
        </Show>
        <Show when={{m.items.length > 0}} fallback={{<Text class="text-sm text-slate-500">empty</Text>}}>
          <For each={{m.items}} key={{(it) => it.id}}{where_attr}>
            {{(item, idx) => <ItemRow item={{item}} rank={{idx}} onRemoveAll={{() => pruneFirstInactive(m)}} />}}
          </For>
        </Show>
      </Show>
{portal_block}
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
        "btn-inc",
        "btn-undo",
        "btn-mode",
        "btn-sub",
        "btn-add",
        "btn-rem",
        "btn-rev",
        "btn-page",
        "btn-modal",
    ];
    let n_steps = rng.range(8) + 10;
    let mut steps = Vec::with_capacity(n_steps + 2);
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
    // Always exercise an explicit page round-trip at the end!
    steps.push(RandomUiStep::PressDebugName("btn-page".to_owned()));
    steps.push(RandomUiStep::PressDebugName("btn-page".to_owned()));

    RandomUiCase {
        seed,
        source_tsx,
        steps,
    }
}
