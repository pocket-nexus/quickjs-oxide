//! Single-frontend Optimized Incremental Backend IR assembly (`D9`, `D15`, `D17`),
//! direct `.oxc` bytecode compilation via [`ModuleIrLinker`], and the `PUI801` / `PUI802`
//! Perceus ownership qualification gate (`docs/perceus-ui/implementation.md` Sections 2.5–2.8, 6, 7).
//!
//! Zero TypeScript source-text generation or re-parsing (`D9`); zero duplicate runtime
//! kernel strings (`D15`).
#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::BTreeMap;

use crate::engine::api::image::{DeclaredOwnership, PerceusFunctionReport};
use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::{PerceusIssueKind, TsTypeHint};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::diag::{
    UiDiagnostic, UiDiagnosticKind, UiRelatedSpan, UiSeverity, UiSpan,
};
use crate::engine::compiler::ui::dirty::DirtyAllocation;
use crate::engine::compiler::ui::emitter::{
    JumpOp, ModuleClosureTarget, ModuleIrLinker, StackFnBuilder, compile_bundle_fn_to_oxc,
};
use crate::engine::compiler::ui::model::{ModelLayout, ModelType, synthesize_model_codecs};
use crate::engine::compiler::ui::module_graph::{LinkedProgram, ModuleId, ModuleRole};
use crate::engine::compiler::ui::reference::{
    ProgramStyles, allocate_canonical_module_locals_for_mode, build_app_manifest_json,
    emit_bundle_global_preseed, expand_jsx_and_prepare_modules, populate_namespace_objects,
};
use crate::engine::compiler::ui::report::{
    DirtyClassReport, DirtyDomainReport, TxReportEntry, UiBuildReport,
};
use crate::engine::compiler::ui::summary::ProgramSummaries;
use crate::engine::compiler::ui::tx::{
    CompiledTransactions, DirtyRuntimeSlots, LensRegistry, OwnershipObligation,
    compile_transactions, synthesize_step_pipeline,
};
use crate::engine::compiler::ui::view::{CompiledViews, HostEncoding, compile_views};

/// Assembled & verified build artifacts for a Perceus-UI application.
#[derive(Clone, Debug)]
pub struct AssembledUiArtifact {
    pub oxc_bytes: Vec<u8>,
    pub generated_ts_debug: String,
    pub styles_json: String,
    pub app_manifest_json: String,
    pub build_report: UiBuildReport,
    pub perceus_reports: Vec<String>,
    pub view_plan: Option<crate::engine::compiler::ui::plan::ViewPlan>,
    pub tx_plan_audits: Vec<crate::engine::compiler::ui::plan::TxPlanEmissionAudit>,
}

/// Assemble the Optimized Incremental Backend directly in [`ModuleIrLinker`], compile it to `.oxc`
/// bytecode with zero TS-text round-trip, and verify all `PUI801` / `PUI802` Perceus ownership
/// contracts (`TreeUniqueInOut` on `tx`/`step` and `TreeBorrow` on `view`/`codec`/`checkpoint`/`subs`).
pub fn assemble_and_compile_oxc(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    styles: &ProgramStyles,
    host_encoding: HostEncoding,
    strict_mode: bool,
    verify_perceus_gate: bool,
    perceus_enabled: bool,
    dirty_bits_enabled: bool,
) -> Option<AssembledUiArtifact> {
    if prog
        .diagnostics
        .iter()
        .any(|d| d.severity == UiSeverity::Error)
    {
        return None;
    }

    let entry_filename = prog
        .modules
        .get(prog.entry_module)
        .map_or("__pui_bundle.tsx", |m| m.logical_path.as_str())
        .to_owned();
    let entry_mod = prog.entry_module;
    let entry_span = prog.app.as_ref().map_or_else(Span::default, |a| a.span);

    let report_internal_err = |prog: &mut LinkedProgram, err_msg: String| {
        let sp = prog
            .app
            .as_ref()
            .map(|a| prog.span_of(a.module_id, a.span))
            .unwrap_or_else(|| UiSpan::point(&entry_filename, 1, 1));
        let diagnostic_code = if err_msg.contains("limit")
            || err_msg.contains("overflow")
            || err_msg.contains("too many")
            || err_msg.contains("register")
        {
            "PUI802"
        } else {
            "PUI801"
        };
        prog.diagnostics.push(UiDiagnostic::for_code(
            diagnostic_code,
            strict_mode,
            sp,
            format!("Optimized backend lowering failed: {err_msg}"),
            "Split large expressions or simplify model/component structure.",
        ));
    };

    let has_migrate = prog.app.as_ref().is_some_and(|a| {
        a.migrate_sym.is_some()
            || prog.modules[a.module_id]
                .tree
                .functions
                .first()
                .is_some_and(|f| {
                    f.string_constants
                        .contains_key(&crate::engine::value::JsString::from_static("migrate"))
                })
    });
    let needs_copy_fallback = !strict_mode
        && summaries.tx_plans.iter().any(|p| {
            matches!(
                p.execution_mode,
                crate::engine::compiler::ui::plan::TxExecutionMode::CopyFallback { .. }
            )
        });
    let mut linker = ModuleIrLinker::new();
    let links = match allocate_canonical_module_locals_for_mode(
        prog,
        Some((
            layout,
            styles,
            host_encoding == HostEncoding::CommandBuffer,
            needs_copy_fallback,
        )),
        &mut linker,
        true,
    ) {
        Ok(l) => l,
        Err(e) => {
            report_internal_err(prog, e);
            return None;
        }
    };
    if let Err(e) = emit_bundle_global_preseed(&mut linker, &layout.schema_hash, true, styles) {
        report_internal_err(prog, e);
        return None;
    }

    let share_loc = match links.lookup_framework_export(prog, "share") {
        Ok(loc) => loc,
        Err(e) => {
            report_internal_err(prog, e);
            return None;
        }
    };
    let needs_shared_encode = layout.structs.iter().any(|s| {
        s.fields
            .iter()
            .any(|f| matches!(f.ty, ModelType::Shared | ModelType::PermissivePlain))
    }) || matches!(
        layout.root_type,
        Some(ModelType::Shared | ModelType::PermissivePlain)
    );
    let encode_plain_loc = if needs_shared_encode {
        links.lookup_framework_export(prog, "encode").ok()
    } else {
        None
    };
    let (codecs, codec_inits) =
        match synthesize_model_codecs(layout, &mut linker, Some(share_loc), encode_plain_loc) {
            Ok(c) => c,
            Err(e) => {
                report_internal_err(prog, e);
                return None;
            }
        };

    let schemas = layout.shared_ts_schemas();
    let (mut dirty_slots, dirty_inits) =
        match DirtyRuntimeSlots::allocate(dirty, &mut linker, &links, prog, schemas.clone()) {
            Ok(d) => d,
            Err(e) => {
                report_internal_err(prog, e);
                return None;
            }
        };

    let tx_out = match compile_transactions(
        prog,
        layout,
        summaries,
        dirty,
        &codecs,
        &mut dirty_slots,
        &mut linker,
        &links,
        strict_mode,
    ) {
        Ok(t) => t,
        Err(e) => {
            report_internal_err(prog, e);
            return None;
        }
    };

    let mut lenses = LensRegistry::new(layout.root_type.clone());
    let view_out = match compile_views(
        prog,
        layout,
        summaries,
        dirty,
        &mut dirty_slots,
        styles,
        &tx_out,
        &mut lenses,
        &mut linker,
        &links,
        host_encoding,
        dirty_bits_enabled,
    ) {
        Ok(v) => v,
        Err(e) => {
            report_internal_err(prog, e);
            return None;
        }
    };

    // Abort only if an actual error occurred (`D17`: findings fail strict builds via `UiSeverity::Error`,
    // and are listed without aborting in permissive builds).
    if prog
        .diagnostics
        .iter()
        .any(|d| d.severity == UiSeverity::Error)
    {
        return None;
    }

    // Pre-initialize synthesized codecs, dirty helpers, 1-step updaters, and view units
    // before module top-level bodies execute.
    for &(loc, c_idx) in codec_inits
        .iter()
        .chain(dirty_inits.iter())
        .chain(tx_out.fn_inits.iter())
        .chain(view_out.fn_inits.iter())
    {
        linker.bundle.emit(Instruction::FClosure(c_idx));
        linker.bundle.emit(Instruction::PutLocal(loc));
    }

    // Merge synthetic closures added to authored modules by `tx.rs` and `view.rs`
    let mut merged_extra: BTreeMap<ModuleId, BTreeMap<u16, ModuleClosureTarget>> = BTreeMap::new();
    for (&mid, list) in &tx_out.extra_module_closures {
        let map = merged_extra.entry(mid).or_default();
        for (cv, target) in list {
            map.insert(*cv, target.clone());
        }
    }
    for (&mid, list) in &view_out.extra_module_closures {
        let map = merged_extra.entry(mid).or_default();
        for (cv, target) in list {
            map.insert(*cv, target.clone());
        }
    }

    let prepared = match expand_jsx_and_prepare_modules(prog, &links, false, Some(&merged_extra)) {
        Ok(p) => p,
        Err(e) => {
            report_internal_err(prog, e);
            return None;
        }
    };
    if let Err(e) = linker.link_modules(prepared) {
        report_internal_err(prog, e);
        return None;
    }
    if let Err(e) = populate_namespace_objects(prog, &links, &mut linker) {
        report_internal_err(prog, e);
        return None;
    }

    // Synthesize lens wrappers, `__pui_step_one`, and `__pui_app_step` AFTER `link_modules`
    // so every authored `tx` function precedes its callers in `bundle_fn.constants`!
    let (app_step_loc, step_inits, step_obligations) = match synthesize_step_pipeline(
        prog,
        layout,
        dirty,
        &mut dirty_slots,
        &tx_out,
        &lenses,
        &mut linker,
        &links,
    ) {
        Ok(s) => s,
        Err(e) => {
            report_internal_err(prog, e);
            return None;
        }
    };

    for &(loc, c_idx) in &step_inits {
        linker.bundle.emit(Instruction::FClosure(c_idx));
        linker.bundle.emit(Instruction::PutLocal(loc));
    }

    // Emit Protocol v1 lifecycle wrappers (`__pui_app_init`, `__pui_app_view`,
    // `__pui_app_checkpoint`, `__pui_app_recover`) and call `__pui_boot(...)`!
    let mut lifecycle_obligations: Vec<OwnershipObligation> = Vec::new();
    if let Err(e) = emit_protocol_boot_tail(
        prog,
        layout,
        dirty,
        &dirty_slots,
        &codecs,
        &view_out,
        app_step_loc,
        host_encoding,
        has_migrate,
        entry_mod,
        entry_span,
        &mut linker,
        &links,
        &mut lifecycle_obligations,
    ) {
        report_internal_err(prog, e);
        return None;
    }

    linker.bundle.emit(Instruction::Undefined);
    linker.bundle.emit(Instruction::Return);
    linker.bundle.eliminate_dead_hoisted_functions();

    let global_names = linker.global_names().to_vec();
    let bundle_fn = match linker.bundle.finish(&entry_filename, schemas.clone()) {
        Ok(f) => f,
        Err(e) => {
            report_internal_err(prog, e);
            return None;
        }
    };

    let mut all_obligations: Vec<OwnershipObligation> = Vec::new();
    for fn_name in &codecs.borrow_fn_names {
        all_obligations.push((fn_name.clone(), entry_mod, entry_span, false));
    }
    all_obligations.extend(tx_out.ownership_obligations.iter().cloned());
    all_obligations.extend(view_out.ownership_obligations.iter().cloned());
    all_obligations.extend(step_obligations);
    all_obligations.extend(lifecycle_obligations);

    let declared_contracts: Vec<(String, DeclaredOwnership)> =
        if perceus_enabled && verify_perceus_gate {
            all_obligations
                .iter()
                .map(|(fn_name, _, _, expect_unique)| {
                    let contract = if *expect_unique {
                        DeclaredOwnership::TreeUniqueInOut
                    } else {
                        DeclaredOwnership::TreeBorrow
                    };
                    (fn_name.clone(), contract)
                })
                .collect()
        } else {
            Vec::new()
        };

    let (oxc_bytes, raw_diags, fn_reports) = match compile_bundle_fn_to_oxc(
        bundle_fn,
        &global_names,
        &entry_filename,
        schemas,
        perceus_enabled,
        perceus_enabled,
        perceus_enabled,
        &declared_contracts,
    ) {
        Ok(res) => res,
        Err(err_msg) => {
            report_internal_err(prog, err_msg);
            return None;
        }
    };

    // `PUI801` / `PUI802` Ownership & Frame-Window Qualification Gate (`Implementation §2.8`):
    // Check every `TreeUniqueInOut` (`tx`, `step`, path setters, lens updaters) and
    // `TreeBorrow` (`view`, `encode`, `clone`, `checkpoint`, `subscriptions`) function
    // against its structured `PerceusFunctionReport` (`E1`).
    if verify_perceus_gate && perceus_enabled {
        let mut reports_by_name: BTreeMap<&str, &PerceusFunctionReport> = BTreeMap::new();
        for rep in &fn_reports {
            reports_by_name.insert(rep.function_name.as_str(), rep);
        }

        let mut view_unit_labels: BTreeMap<String, String> = BTreeMap::new();
        for u in &view_out.view_plan.units {
            view_unit_labels.insert(
                format!("$M{}", u.unit_id),
                format!("`{}` (mount unit `$M{}`)", u.label, u.unit_id),
            );
            view_unit_labels.insert(
                format!("$P{}", u.unit_id),
                format!("`{}` (patch unit `$P{}`)", u.label, u.unit_id),
            );
        }

        for (fn_name, orig_mod, orig_span, expect_unique) in &all_obligations {
            if let Some(rep) = reports_by_name.get(fn_name.as_str())
                && !rep.declared_granted()
            {
                let primary_issue = rep
                    .issues
                    .iter()
                    .find(|i| i.kind != PerceusIssueKind::DeclaredOwnershipNotGranted)
                    .or_else(|| rep.issues.first());
                let is_frame_limit = rep
                    .issues
                    .iter()
                    .any(|i| i.kind == PerceusIssueKind::FrameLimitExceeded);
                let first_issue = primary_issue.map(|i| i.message.clone()).unwrap_or_else(|| {
                    if *expect_unique {
                        "Perceus planner could not prove unique in-place tree reuse".to_owned()
                    } else {
                        "model/focus parameter escaped tree-borrow analysis".to_owned()
                    }
                });

                let display_fn = if let Some(lbl) = view_unit_labels.get(fn_name.as_str()) {
                    lbl.clone()
                } else if fn_name == "__pui_reconcile_subs" {
                    "`subscriptions` (`__pui_reconcile_subs`)".to_owned()
                } else if let Some(rest) = fn_name.strip_prefix("__pui_tx_")
                    && let Some((_, tx_label)) = rest.split_once('_')
                {
                    format!("`{tx_label}` (`{fn_name}`)")
                } else {
                    format!("`{fn_name}`")
                };

                let outer_sp = prog.span_of(*orig_mod, *orig_span);
                let (sp, related) = if let Some(issue) = primary_issue
                    && (issue.span.line > 1 || issue.span.column > 1)
                    && issue.span.line >= outer_sp.start_line
                {
                    let inner_sp = resolve_line_col_span_in_module(
                        prog,
                        *orig_mod,
                        &outer_sp.file,
                        issue.span.line,
                        issue.span.column,
                    );
                    let rel = if inner_sp.start_line != outer_sp.start_line {
                        vec![UiRelatedSpan {
                            message: format!("within {display_fn} declared here"),
                            span: outer_sp,
                        }]
                    } else {
                        Vec::new()
                    };
                    (inner_sp, rel)
                } else {
                    (outer_sp, Vec::new())
                };

                let mut diag = if is_frame_limit {
                    if *expect_unique {
                        UiDiagnostic::for_code(
                            "PUI802",
                            strict_mode,
                            sp,
                            format!(
                                "Transaction/step function {display_fn} exceeded the Perceus register/liveness frame budget ({first_issue}).",
                            ),
                            "Split this transaction into smaller helper transactions or target a narrower `Draft<Slice>`.",
                        )
                    } else {
                        UiDiagnostic::for_code(
                            "PUI802",
                            strict_mode,
                            sp,
                            format!(
                                "View/subscription unit {display_fn} exceeded the Perceus register/liveness frame budget ({first_issue}).",
                            ),
                            "Extract large sections of JSX (such as modals, tabs, sidebars, or complex `<Show>`/`<For>` branches) into smaller child components (`function ChildPanel(props: { ... })`).",
                        )
                    }
                } else if *expect_unique {
                    let hint = match primary_issue.map(|i| i.kind) {
                        Some(PerceusIssueKind::SubtreeEscape) => {
                            "Access or mutate linear `Draft` paths directly (or finish read-only local slice reads before mutating), use linear `Draft<T[]>` methods (`push`, `removeAt`, `move`, `swap`), or copy out explicitly with `clone(slice)` / `share(slice)`."
                        }
                        _ => {
                            "Ensure every path mutates or returns the draft linearly without sharing non-scalar references or falling back to whole-object copies."
                        }
                    };
                    UiDiagnostic::for_code(
                        "PUI801",
                        strict_mode,
                        sp,
                        format!(
                            "Transaction/step function {display_fn} failed Perceus in-place ownership qualification (`unique={}`, `tree_unique={}`, `subtree_escapes={}`: {first_issue}).",
                            rep.granted_unique, rep.granted_tree_unique, rep.subtree_object_escapes,
                        ),
                        hint,
                    )
                } else {
                    let hint = match primary_issue.map(|i| i.kind) {
                        Some(PerceusIssueKind::SubtreeEscape) => {
                            "Read scalar fields directly from `Focus<T>`, use borrow-only array helpers (`find`, `count`, `some`, `select`), or copy out explicitly with `clone(slice)` / `share(slice)` instead of passing or storing linear subtrees as values."
                        }
                        Some(
                            PerceusIssueKind::ParameterEscape
                            | PerceusIssueKind::TreeBorrowDisqualified,
                        ) => {
                            "Ensure helper functions receiving `m` / `Focus<T>` annotate their parameter as `Focus<Slice>` and only borrow fields without storing or returning linear subtrees (if an inner child unit or helper failed above, fix it first)."
                        }
                        _ => {
                            "Ensure the function only reads fields of `Focus<T>` (or `Shared<T>` islands) and never stores, destructures, or captures linear model subtrees."
                        }
                    };
                    UiDiagnostic::for_code(
                        "PUI801",
                        strict_mode,
                        sp,
                        format!(
                            "View/borrowing function {display_fn} failed Perceus read-only borrow qualification (`borrow=0x{:x}`, `tree_borrow={}`, `subtree_escapes={}`: {first_issue}).",
                            rep.borrow_args, rep.granted_tree_borrow, rep.subtree_object_escapes,
                        ),
                        hint,
                    )
                };
                if !related.is_empty() {
                    diag.related = related;
                }
                prog.diagnostics.push(diag);
            }
        }
    }

    if prog
        .diagnostics
        .iter()
        .any(|d| d.severity == UiSeverity::Error)
    {
        return None;
    }

    let qualified_count = fn_reports
        .iter()
        .filter(|r| !r.is_root && (r.granted_unique || r.borrow_args != 0))
        .count();

    let app_manifest_json =
        build_app_manifest_json(prog, layout, summaries, "optimized", strict_mode);

    let build_report = build_optimized_report(
        prog,
        layout,
        summaries,
        dirty,
        styles,
        &tx_out,
        &view_out,
        strict_mode,
        oxc_bytes.len(),
        qualified_count,
    );

    let ir_summary = format_ir_debug_summary(
        layout,
        &links.ordered_modules,
        styles,
        &tx_out,
        &view_out,
        &fn_reports,
        strict_mode,
    );

    Some(AssembledUiArtifact {
        oxc_bytes,
        generated_ts_debug: ir_summary,
        styles_json: styles.styles_json.clone(),
        app_manifest_json,
        build_report,
        perceus_reports: raw_diags,
        view_plan: Some(view_out.view_plan),
        tx_plan_audits: tx_out.plan_audits,
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_protocol_boot_tail(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    dirty_slots: &DirtyRuntimeSlots,
    codecs: &crate::engine::compiler::ui::model::SynthesizedCodecs,
    view_out: &CompiledViews,
    app_step_loc: u16,
    host_encoding: HostEncoding,
    has_migrate: bool,
    entry_mod: ModuleId,
    entry_span: Span,
    linker: &mut ModuleIrLinker,
    links: &crate::engine::compiler::ui::reference::BundleModuleLinks,
    obligations: &mut Vec<OwnershipObligation>,
) -> Result<(), String> {
    let schemas = layout.shared_ts_schemas();
    let root_ty = layout
        .root_type
        .clone()
        .unwrap_or(ModelType::PermissivePlain);
    let root_hint = layout.ts_hint_for(&root_ty);

    let boot_loc = links.lookup_framework_export(
        prog,
        if has_migrate {
            "__pui_boot"
        } else {
            "__pui_bootAot"
        },
    )?;
    let call_user_init_loc = links.lookup_framework_export(prog, "__pui_callUserInit")?;
    let notify_rec_loc = links.lookup_framework_export(prog, "__pui_notifyRecoverError")?;
    let has_workspaces = !prog.buffers.is_empty();
    let snap_ws_loc = links.lookup_framework_export(prog, "__pui_snapshotWorkspaces")?;
    let rest_ws_loc = links.lookup_framework_export(prog, "__pui_restoreWorkspaces")?;
    let flush_ops_loc = links.lookup_framework_export(prog, "__pui_flushOps")?;
    let sub_begin_loc = links.lookup_framework_export(prog, "__pui_subBegin")?;
    let sub_end_loc = links.lookup_framework_export(prog, "__pui_subEnd")?;

    // Resolve or synthesize `root_encode` and `root_decode_text`
    let (root_enc_name, root_enc_loc) = if let Some(pair) = codecs.encode_locals.get(&root_ty) {
        pair.clone()
    } else {
        let json_gcv = linker.ensure_global("JSON")?;
        let loc = linker.bundle.alloc_local(
            Some("__pui_encode_root_scalar"),
            false,
            false,
            TsTypeHint::Unknown,
        )?;
        let mut eb = StackFnBuilder::new(Some("__pui_encode_root_scalar"));
        eb.add_param("v", root_hint)?;
        eb.set_return_hint(TsTypeHint::Primitive);
        let jcv = eb.capture_parent_global(json_gcv, "JSON")?;
        eb.emit(Instruction::GetVar(jcv));
        eb.get_field2("stringify")?;
        eb.emit(Instruction::GetArg(0));
        eb.emit(Instruction::CallMethod(1));
        eb.emit(Instruction::Return);
        let euf = eb.finish("__pui_boot.ts", schemas.clone())?;
        let ec = linker.bundle.add_child(euf)?;
        linker.bundle.emit(Instruction::FClosure(ec));
        linker.bundle.emit(Instruction::PutLocal(loc));
        ("__pui_encode_root_scalar".to_owned(), loc)
    };

    let (root_dec_name, root_dec_loc) = if let Some(pair) = codecs.decode_text_locals.get(&root_ty)
    {
        pair.clone()
    } else {
        let json_gcv = linker.ensure_global("JSON")?;
        let loc = linker.bundle.alloc_local(
            Some("__pui_decode_root_scalar"),
            false,
            false,
            TsTypeHint::Unknown,
        )?;
        let mut db = StackFnBuilder::new(Some("__pui_decode_root_scalar"));
        db.add_param("t", TsTypeHint::Primitive)?;
        db.set_return_hint(root_hint);
        let jcv = db.capture_parent_global(json_gcv, "JSON")?;
        db.emit(Instruction::GetVar(jcv));
        db.get_field2("parse")?;
        db.emit(Instruction::GetArg(0));
        db.emit(Instruction::CallMethod(1));
        db.emit(Instruction::Return);
        let duf = db.finish("__pui_boot.ts", schemas.clone())?;
        let dc = linker.bundle.add_child(duf)?;
        linker.bundle.emit(Instruction::FClosure(dc));
        linker.bundle.emit(Instruction::PutLocal(loc));
        ("__pui_decode_root_scalar".to_owned(), loc)
    };

    // Lifecycle state locals on `bundle_fn`
    let mounted_once_loc = linker
        .bundle
        .alloc_local(None, false, false, TsTypeHint::Bool)?;
    linker.bundle.push_bool(false);
    linker.bundle.emit(Instruction::PutLocal(mounted_once_loc));

    let ckpt_text_loc = linker
        .bundle
        .alloc_local(None, false, false, TsTypeHint::Primitive)?;
    linker.bundle.push_str("")?;
    linker.bundle.emit(Instruction::PutLocal(ckpt_text_loc));

    let ckpt_ws_loc = if has_workspaces {
        let l = linker
            .bundle
            .alloc_local(None, false, false, TsTypeHint::Unknown)?;
        linker.bundle.emit(Instruction::ArrayFrom(0));
        linker.bundle.emit(Instruction::PutLocal(l));
        Some(l)
    } else {
        None
    };

    // 1. `$bi(): Model` (encodes initial checkpoint and tail-returns `rc == 1` `Unique` cloned `PackedStruct` tree,
    // preserving non-finite floats like `Infinity` and non-JSON `Shared<T>` values like `Shared<Map>`!)
    let app_init_loc = linker
        .bundle
        .alloc_local(None, false, false, TsTypeHint::Unknown)?;
    {
        let mut ib = StackFnBuilder::new(Some("$bi"));
        ib.set_return_hint(root_hint);
        let m_loc = ib.alloc_local(None, false, false, TsTypeHint::Unknown)?;
        let cui_cv =
            ib.capture_parent_local(call_user_init_loc, "__pui_callUserInit", false, false)?;
        let mo_cv =
            ib.capture_parent_local(mounted_once_loc, "__pui_mounted_once", false, false)?;
        let enc_cv = ib.capture_parent_local(root_enc_loc, &root_enc_name, false, false)?;
        let ct_cv = ib.capture_parent_local(ckpt_text_loc, "__pui_ckpt_text", false, false)?;

        ib.push_bool(false);
        ib.emit(Instruction::PutVarRef(mo_cv));
        dirty_slots.emit_mark_all_words_dirty(dirty, &mut ib)?;

        ib.emit(Instruction::GetVarRef(cui_cv));
        ib.emit(Instruction::Call(0));
        ib.emit(Instruction::PutLocal(m_loc));

        ib.emit(Instruction::GetVarRef(enc_cv));
        ib.emit(Instruction::GetLocal(m_loc));
        ib.emit(Instruction::Call(1));
        ib.emit(Instruction::PutVarRef(ct_cv));

        if let Some(cwl) = ckpt_ws_loc {
            let sw_cv =
                ib.capture_parent_local(snap_ws_loc, "__pui_snapshotWorkspaces", false, false)?;
            let cw_cv = ib.capture_parent_local(cwl, "__pui_ckpt_ws", false, false)?;
            ib.emit(Instruction::GetVarRef(sw_cv));
            ib.emit(Instruction::Call(0));
            ib.emit(Instruction::PutVarRef(cw_cv));
        }

        if let Some((dv_name, dv_loc)) = codecs.decode_val_locals.get(&root_ty) {
            let dv_cv = ib.capture_parent_local(*dv_loc, dv_name, false, false)?;
            ib.emit(Instruction::GetVarRef(dv_cv));
            ib.emit(Instruction::GetLocal(m_loc));
            ib.emit(Instruction::Undefined);
            ib.emit(Instruction::PutLocal(m_loc));
            ib.emit(Instruction::Call(1));
            ib.emit(Instruction::Return);
        } else {
            ib.emit(Instruction::GetLocal(m_loc));
            ib.emit(Instruction::Undefined);
            ib.emit(Instruction::PutLocal(m_loc));
            ib.emit(Instruction::Return);
        }
        let iuf = ib.finish("__pui_boot.ts", schemas.clone())?;
        let ic = linker.bundle.add_child(iuf)?;
        linker.bundle.emit(Instruction::FClosure(ic));
        linker.bundle.emit(Instruction::PutLocal(app_init_loc));
    }

    // 1b. `$bd(text: string): Model` (resets mount state, records checkpoint, tail-returns `Unique` decoded `Model`)
    let app_dec_loc = linker
        .bundle
        .alloc_local(None, false, false, TsTypeHint::Unknown)?;
    {
        let mut db = StackFnBuilder::new(Some("$bd"));
        db.add_param("t", TsTypeHint::Primitive)?;
        db.set_return_hint(root_hint);
        let mo_cv =
            db.capture_parent_local(mounted_once_loc, "__pui_mounted_once", false, false)?;
        let ct_cv = db.capture_parent_local(ckpt_text_loc, "__pui_ckpt_text", false, false)?;
        let dec_cv = db.capture_parent_local(root_dec_loc, &root_dec_name, false, false)?;

        db.push_bool(false);
        db.emit(Instruction::PutVarRef(mo_cv));
        dirty_slots.emit_mark_all_words_dirty(dirty, &mut db)?;

        db.emit(Instruction::GetArg(0));
        db.emit(Instruction::PutVarRef(ct_cv));

        if let Some(cwl) = ckpt_ws_loc {
            let sw_cv =
                db.capture_parent_local(snap_ws_loc, "__pui_snapshotWorkspaces", false, false)?;
            let cw_cv = db.capture_parent_local(cwl, "__pui_ckpt_ws", false, false)?;
            db.emit(Instruction::GetVarRef(sw_cv));
            db.emit(Instruction::Call(0));
            db.emit(Instruction::PutVarRef(cw_cv));
        }

        db.emit(Instruction::GetVarRef(dec_cv));
        db.emit(Instruction::GetArg(0));
        db.emit(Instruction::Call(1));
        db.emit(Instruction::Return);
        let duf = db.finish("__pui_boot.ts", schemas.clone())?;
        let dc = linker.bundle.add_child(duf)?;
        linker.bundle.emit(Instruction::FClosure(dc));
        linker.bundle.emit(Instruction::PutLocal(app_dec_loc));
    }

    // 2. `$bv(m: Model): void` (`TreeBorrow`!)
    let app_view_loc = linker
        .bundle
        .alloc_local(None, false, false, TsTypeHint::Unknown)?;
    {
        let mut vb = StackFnBuilder::new(Some("$bv"));
        vb.add_param("m", root_hint)?;
        let err_loc = vb.alloc_local(Some("viewErr"), false, false, TsTypeHint::Unknown)?;
        let mo_cv =
            vb.capture_parent_local(mounted_once_loc, "__pui_mounted_once", false, false)?;
        let sb_cv = vb.capture_parent_local(sub_begin_loc, "__pui_subBegin", false, false)?;
        let se_cv = vb.capture_parent_local(sub_end_loc, "__pui_subEnd", false, false)?;

        let patch_branch = vb.new_label();
        let after_render = vb.new_label();
        let catch_lbl = vb.new_label();

        vb.emit_jump(JumpOp::Catch, catch_lbl);

        vb.emit(Instruction::GetVarRef(mo_cv));
        vb.emit_jump(JumpOp::IfTrue, patch_branch);

        // First mount (or remount after view error / recovery)
        vb.push_bool(true);
        vb.emit(Instruction::PutVarRef(mo_cv));
        if let Some(rm_loc) = view_out.root_mount_local {
            let rm_cv = vb.capture_parent_local(rm_loc, "__pui_view_mount", false, false)?;
            vb.emit(Instruction::GetVarRef(rm_cv));
            vb.emit(Instruction::GetArg(0));
            vb.emit(Instruction::Call(1));
            vb.emit(Instruction::Drop);
        }
        vb.emit(Instruction::GetVarRef(sb_cv));
        vb.emit(Instruction::Call(0));
        vb.emit(Instruction::Drop);
        if let Some(sub_loc) = view_out.subs_fn_local {
            let sub_cv = vb.capture_parent_local(sub_loc, "__pui_reconcile_subs", false, false)?;
            vb.emit(Instruction::GetVarRef(sub_cv));
            vb.emit(Instruction::GetArg(0));
            vb.emit(Instruction::Call(1));
            vb.emit(Instruction::Drop);
        }
        vb.emit(Instruction::GetVarRef(se_cv));
        vb.emit(Instruction::Call(0));
        vb.emit(Instruction::Drop);
        vb.emit_jump(JumpOp::Goto, after_render);

        // Incremental patch (inline direct call to root unit `patch(m, __pui_root_inst)`)
        vb.bind_label(patch_branch)?;
        if let Some((ref rp_name, rp_loc)) = view_out.root_direct_patch {
            let rp_cv = vb.capture_parent_local(rp_loc, rp_name, false, false)?;
            let ri_cv =
                vb.capture_parent_local(view_out.root_inst_local, "__pui_root_inst", false, false)?;
            vb.emit(Instruction::GetVarRef(rp_cv));
            vb.emit(Instruction::GetArg(0));
            vb.emit(Instruction::GetVarRef(ri_cv));
            vb.emit(Instruction::Call(2));
            vb.emit(Instruction::Drop);
        }
        if let Some(sub_loc) = view_out.subs_fn_local
            && !dirty.subscription_mask.is_zero()
            && let Some(root_words) = dirty_slots.domain_words.first()
        {
            let run_subs_lbl = vb.new_label();
            let skip_subs_lbl = vb.new_label();
            let mut emitted_check = false;
            for (w_idx, &mask_bits) in dirty.subscription_mask.words.iter().enumerate() {
                if mask_bits == 0 {
                    continue;
                }
                if let Some(&w_loc) = root_words.get(w_idx) {
                    emitted_check = true;
                    let wname = format!("__pui_d0_w{w_idx}");
                    let w_cv = vb.capture_parent_local(w_loc, &wname, false, false)?;
                    vb.emit(Instruction::GetVarRef(w_cv));
                    vb.push_i32(mask_bits as i32);
                    vb.emit(Instruction::BitAnd);
                    vb.push_i32(0);
                    vb.emit(Instruction::StrictNeq);
                    vb.emit_jump(JumpOp::IfTrue, run_subs_lbl);
                }
            }
            if emitted_check {
                vb.emit_jump(JumpOp::Goto, skip_subs_lbl);
                vb.bind_label(run_subs_lbl)?;
                let sub_cv =
                    vb.capture_parent_local(sub_loc, "__pui_reconcile_subs", false, false)?;
                vb.emit(Instruction::GetVarRef(sb_cv));
                vb.emit(Instruction::Call(0));
                vb.emit(Instruction::Drop);
                vb.emit(Instruction::GetVarRef(sub_cv));
                vb.emit(Instruction::GetArg(0));
                vb.emit(Instruction::Call(1));
                vb.emit(Instruction::Drop);
                vb.emit(Instruction::GetVarRef(se_cv));
                vb.emit(Instruction::Call(0));
                vb.emit(Instruction::Drop);
                vb.bind_label(skip_subs_lbl)?;
            }
        }

        vb.bind_label(after_render)?;
        vb.emit(Instruction::DropCatch);
        let has_any_local_state = view_out
            .view_plan
            .units
            .iter()
            .any(|u| u.slot_counts.loc_nums > 0 || u.slot_counts.loc_strs > 0);
        if has_any_local_state {
            let cfld_loc = links.lookup_framework_export(prog, "__pui_clearFrameLocalDirty")?;
            let cfld_cv =
                vb.capture_parent_local(cfld_loc, "__pui_clearFrameLocalDirty", false, false)?;
            vb.emit(Instruction::GetVarRef(cfld_cv));
            vb.emit(Instruction::Call(0));
            vb.emit(Instruction::Drop);
        }
        dirty_slots.emit_clear_all_words(&mut vb)?;
        vb.emit(Instruction::Undefined);
        vb.emit(Instruction::Return);

        // View error boundary: unmount stale root, reset mount state, rethrow to host
        vb.bind_label(catch_lbl)?;
        vb.emit(Instruction::PutLocal(err_loc));
        if let Some(ru_loc) = view_out.root_unmount_local {
            let skip_unmount = vb.new_label();
            let ri_cv =
                vb.capture_parent_local(view_out.root_inst_local, "__pui_root_inst", false, false)?;
            vb.emit(Instruction::GetVarRef(mo_cv));
            vb.emit_jump(JumpOp::IfFalse, skip_unmount);
            vb.emit(Instruction::GetVarRef(ri_cv));
            vb.push_i32(0);
            vb.emit(Instruction::Gt);
            vb.emit_jump(JumpOp::IfFalse, skip_unmount);

            let ru_cv = vb.capture_parent_local(ru_loc, "__pui_root_unmount", false, false)?;
            vb.emit(Instruction::GetVarRef(ru_cv));
            vb.emit(Instruction::GetVarRef(ri_cv));
            vb.push_i32(1); // destroyHost = 1
            vb.emit(Instruction::Call(2));
            vb.emit(Instruction::Drop);
            vb.push_i32(0);
            vb.emit(Instruction::PutVarRef(ri_cv));
            vb.bind_label(skip_unmount)?;
        }
        vb.push_bool(false);
        vb.emit(Instruction::PutVarRef(mo_cv));
        dirty_slots.emit_mark_all_words_dirty(dirty, &mut vb)?;
        vb.emit(Instruction::GetLocal(err_loc));
        vb.emit(Instruction::Throw);

        let vuf = vb.finish("__pui_boot.ts", schemas.clone())?;
        let vc = linker.bundle.add_child(vuf)?;
        linker.bundle.emit(Instruction::FClosure(vc));
        linker.bundle.emit(Instruction::PutLocal(app_view_loc));

        if root_ty.is_linear_heap() && view_out.root_mount_local.is_some() {
            obligations.push(("$bv".to_owned(), entry_mod, entry_span, false));
        }
    }

    // 3. `$bk(m: Model): void` (`TreeBorrow`!)
    let app_ckpt_loc = linker
        .bundle
        .alloc_local(None, false, false, TsTypeHint::Unknown)?;
    {
        let mut cb = StackFnBuilder::new(Some("$bk"));
        cb.add_param("m", root_hint)?;
        let enc_cv = cb.capture_parent_local(root_enc_loc, &root_enc_name, false, false)?;
        let ct_cv = cb.capture_parent_local(ckpt_text_loc, "__pui_ckpt_text", false, false)?;

        cb.emit(Instruction::GetVarRef(enc_cv));
        cb.emit(Instruction::GetArg(0));
        cb.emit(Instruction::Call(1));
        cb.emit(Instruction::PutVarRef(ct_cv));

        if let Some(cwl) = ckpt_ws_loc {
            let sw_cv =
                cb.capture_parent_local(snap_ws_loc, "__pui_snapshotWorkspaces", false, false)?;
            let cw_cv = cb.capture_parent_local(cwl, "__pui_ckpt_ws", false, false)?;
            cb.emit(Instruction::GetVarRef(sw_cv));
            cb.emit(Instruction::Call(0));
            cb.emit(Instruction::PutVarRef(cw_cv));
        }

        cb.emit(Instruction::Undefined);
        cb.emit(Instruction::Return);

        let cuf = cb.finish("__pui_boot.ts", schemas.clone())?;
        let cc = linker.bundle.add_child(cuf)?;
        linker.bundle.emit(Instruction::FClosure(cc));
        linker.bundle.emit(Instruction::PutLocal(app_ckpt_loc));

        if root_ty.is_linear_heap() {
            obligations.push(("$bk".to_owned(), entry_mod, entry_span, false));
        }
    }

    // 4. `$br(msg: string): Model`
    let app_rec_loc = linker
        .bundle
        .alloc_local(None, false, false, TsTypeHint::Unknown)?;
    {
        let mut rb = StackFnBuilder::new(Some("$br"));
        rb.add_param("m", TsTypeHint::Primitive)?;
        rb.set_return_hint(root_hint);
        let nr_cv =
            rb.capture_parent_local(notify_rec_loc, "__pui_notifyRecoverError", false, false)?;
        let mo_cv =
            rb.capture_parent_local(mounted_once_loc, "__pui_mounted_once", false, false)?;
        let ri_cv =
            rb.capture_parent_local(view_out.root_inst_local, "__pui_root_inst", false, false)?;
        let ct_cv = rb.capture_parent_local(ckpt_text_loc, "__pui_ckpt_text", false, false)?;
        let enc_cv = rb.capture_parent_local(root_enc_loc, &root_enc_name, false, false)?;
        let dec_cv = rb.capture_parent_local(root_dec_loc, &root_dec_name, false, false)?;
        let cui_cv =
            rb.capture_parent_local(call_user_init_loc, "__pui_callUserInit", false, false)?;

        if let Some(cwl) = ckpt_ws_loc {
            let rw_cv =
                rb.capture_parent_local(rest_ws_loc, "__pui_restoreWorkspaces", false, false)?;
            let cw_cv = rb.capture_parent_local(cwl, "__pui_ckpt_ws", false, false)?;
            rb.emit(Instruction::GetVarRef(rw_cv));
            rb.emit(Instruction::GetVarRef(cw_cv));
            rb.emit(Instruction::Call(1));
            rb.emit(Instruction::Drop);
        }

        if let Some(ru_loc) = view_out.root_unmount_local {
            let skip_unmount = rb.new_label();
            rb.emit(Instruction::GetVarRef(mo_cv));
            rb.emit_jump(JumpOp::IfFalse, skip_unmount);
            rb.emit(Instruction::GetVarRef(ri_cv));
            rb.push_i32(0);
            rb.emit(Instruction::Gt);
            rb.emit_jump(JumpOp::IfFalse, skip_unmount);

            let ru_cv = rb.capture_parent_local(ru_loc, "__pui_root_unmount", false, false)?;
            rb.emit(Instruction::GetVarRef(ru_cv));
            rb.emit(Instruction::GetVarRef(ri_cv));
            rb.push_i32(1); // destroyHost = 1
            rb.emit(Instruction::Call(2));
            rb.emit(Instruction::Drop);
            rb.push_i32(0);
            rb.emit(Instruction::PutVarRef(ri_cv));
            rb.bind_label(skip_unmount)?;
        }

        rb.push_bool(false);
        rb.emit(Instruction::PutVarRef(mo_cv));
        dirty_slots.emit_mark_all_words_dirty(dirty, &mut rb)?;

        rb.emit(Instruction::GetVarRef(nr_cv));
        rb.emit(Instruction::GetArg(0));
        rb.emit(Instruction::Call(1));
        rb.emit(Instruction::Drop);

        let fallback_init_lbl = rb.new_label();
        rb.emit(Instruction::GetVarRef(ct_cv));
        rb.get_field("length")?;
        rb.push_i32(0);
        rb.emit(Instruction::Gt);
        rb.emit_jump(JumpOp::IfFalse, fallback_init_lbl);

        rb.emit(Instruction::GetVarRef(dec_cv));
        rb.emit(Instruction::GetVarRef(ct_cv));
        rb.emit(Instruction::Call(1));
        rb.emit(Instruction::Return);

        rb.bind_label(fallback_init_lbl)?;
        rb.emit(Instruction::GetVarRef(dec_cv));
        rb.emit(Instruction::GetVarRef(enc_cv));
        rb.emit(Instruction::GetVarRef(cui_cv));
        rb.emit(Instruction::Call(0));
        rb.emit(Instruction::Call(1));
        rb.emit(Instruction::Call(1));
        rb.emit(Instruction::Return);

        let ruf = rb.finish("__pui_boot.ts", schemas)?;
        let rc = linker.bundle.add_child(ruf)?;
        linker.bundle.emit(Instruction::FClosure(rc));
        linker.bundle.emit(Instruction::PutLocal(app_rec_loc));
    }

    // 5. Call `__pui_bootAot(spec)` or `__pui_boot(spec)` in `linker.bundle`!
    if !has_migrate {
        let needs_timer_globals = links
            .ordered_modules
            .iter()
            .any(|&mid| prog.modules[mid].logical_path == "/__perceus_ui__/test.ts")
            || prog.modules.iter().any(|m| {
                m.role != ModuleRole::Framework
                    && [
                        "setTimeout",
                        "setInterval",
                        "clearTimeout",
                        "clearInterval",
                        "queueMicrotask",
                    ]
                    .iter()
                    .any(|kw| m.raw_source.contains(kw))
            });
        if needs_timer_globals {
            let install_timers_loc =
                links.lookup_framework_export(prog, "__pui_installTimerGlobals")?;
            linker
                .bundle
                .emit(Instruction::GetLocal(install_timers_loc));
            linker.bundle.emit(Instruction::Call(0));
            linker.bundle.emit(Instruction::Drop);
        }
    }
    if !has_migrate && host_encoding == HostEncoding::CommandBuffer {
        let set_enc_loc = links.lookup_framework_export(prog, "__pui_setOpEncoding")?;
        linker.bundle.emit(Instruction::GetLocal(set_enc_loc));
        linker.bundle.push_str("buffer")?;
        linker.bundle.emit(Instruction::Call(1));
        linker.bundle.emit(Instruction::Drop);
    }

    linker.bundle.emit(Instruction::GetLocal(boot_loc));
    linker.bundle.emit(Instruction::Object);

    linker.bundle.push_str(&layout.schema_hash)?;
    linker.bundle.define_field("schema")?;

    linker.bundle.emit(Instruction::GetLocal(app_init_loc));
    linker.bundle.define_field("init")?;

    linker.bundle.emit(Instruction::GetLocal(app_step_loc));
    linker.bundle.define_field("compiledStep")?;

    linker.bundle.emit(Instruction::GetLocal(app_view_loc));
    linker.bundle.define_field("compiledView")?;

    linker.bundle.emit(Instruction::GetLocal(app_ckpt_loc));
    linker.bundle.define_field("compiledCheckpoint")?;

    linker.bundle.emit(Instruction::GetLocal(app_rec_loc));
    linker.bundle.define_field("onRecover")?;

    linker.bundle.emit(Instruction::GetLocal(root_enc_loc));
    linker.bundle.define_field("encode")?;

    linker.bundle.emit(Instruction::GetLocal(app_dec_loc));
    linker.bundle.define_field("decode")?;

    if host_encoding == HostEncoding::CommandBuffer {
        if has_migrate {
            linker.bundle.push_str("buffer")?;
            linker.bundle.define_field("opEncoding")?;
        }
        linker.bundle.emit(Instruction::GetLocal(flush_ops_loc));
        linker.bundle.define_field("flushOps")?;
    }

    if view_out.has_events {
        linker
            .bundle
            .emit(Instruction::GetLocal(view_out.event_dispatcher_local));
        linker.bundle.define_field("eventDispatcher")?;
    }

    if let Some(qcap) = prog.app.as_ref().and_then(|a| a.queue_capacity) {
        linker.bundle.push_i32(qcap as i32);
        linker.bundle.define_field("queueCapacity")?;
    }

    linker.bundle.emit(Instruction::Call(1));
    linker.bundle.emit(Instruction::Drop);

    // Stamp compiler-assigned `tx_id` (`1..=N`), `txName`, and `dirtyBits` onto every authored `tx(...)`
    // callable across all modules AFTER `__pui_boot` resets kernel state!
    let reg_dirty_loc_opt = links
        .lookup_framework_export(prog, "__pui_registerTxDirtyBits")
        .ok();
    if let Ok(set_tx_id_loc) = links.lookup_framework_export(prog, "__pui_setCompiledTxId") {
        for (tx_idx, tx) in prog.txs.iter().enumerate() {
            let m = &prog.modules[tx.module_id];
            if let Some(ir_mod) = m.tree.module.as_ref()
                && let Some(bid) = ir_mod
                    .bindings
                    .iter()
                    .position(|b| b.import.is_none() && m.tree.names.name(b.name) == tx.local_name)
                && let Some(&(tx_loc, _)) = links.canonical_locals.get(&(tx.module_id, bid))
            {
                linker.bundle.emit(Instruction::GetLocal(set_tx_id_loc));
                linker.bundle.emit(Instruction::GetLocal(tx_loc));
                linker.bundle.push_i32(i32::from(tx.tx_id));
                linker.bundle.push_str(&tx.local_name)?;
                linker.bundle.emit(Instruction::Call(3));
                linker.bundle.emit(Instruction::Drop);

                if let Some(reg_dirty_loc) = reg_dirty_loc_opt {
                    let combined_mask = dirty.tx_all_masks.get(tx_idx).cloned().unwrap_or_default();
                    let mask_hex = if combined_mask.words.is_empty() {
                        "0x0".to_owned()
                    } else {
                        let parts: Vec<String> = combined_mask
                            .words
                            .iter()
                            .map(|w| format!("0x{w:08x}"))
                            .collect();
                        parts.join("|")
                    };
                    linker.bundle.emit(Instruction::GetLocal(reg_dirty_loc));
                    linker.bundle.push_i32(i32::from(tx.tx_id));
                    linker.bundle.push_str(&mask_hex)?;
                    linker.bundle.emit(Instruction::Call(2));
                    linker.bundle.emit(Instruction::Drop);
                }
            }
        }
    }
    Ok(())
}

fn build_optimized_report(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    styles: &ProgramStyles,
    tx_out: &CompiledTransactions,
    view_out: &CompiledViews,
    strict_mode: bool,
    oxc_bytes_len: usize,
    qualified_count: usize,
) -> UiBuildReport {
    let finding_count = prog
        .diagnostics
        .iter()
        .filter(|d| d.kind == UiDiagnosticKind::Finding)
        .count();

    let transactions: Vec<TxReportEntry> = tx_out
        .txs
        .iter()
        .map(|txm| {
            let writes = summaries
                .tx_plans
                .get(txm.tx_idx)
                .map(|p| {
                    let (mut u, c, _) = p.derive_write_sets();
                    u.extend(c);
                    u.into_iter().map(|path| path.display_name()).collect()
                })
                .unwrap_or_default();
            TxReportEntry {
                tx_id: txm.tx_id,
                name: txm.name.clone(),
                shapes_emitted: txm.shapes_emitted.clone(),
                write_paths: writes,
                flat_arg_slots: txm.flat_arg_slots,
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

    UiBuildReport {
        schema_hash: layout.schema_hash.clone(),
        backend: "optimized".to_owned(),
        strict: strict_mode,
        finding_count,
        transactions,
        copying_array_ops: summaries.copying_array_ops.clone(),
        share_pack_crossings: summaries.share_pack_crossings.clone(),
        ordinary_calls: summaries.ordinary_calls.clone(),
        split_functions: tx_out.split_functions.clone(),
        dirty_domains,
        merged_dirty_classes: dirty.merged_classes.clone(),
        components: view_out.view_plan.to_component_slot_reports(),
        style_count: styles.record_count,
        subscription_sites: usize::from(view_out.subs_fn_local.is_some()),
        required_capabilities: summaries.required_capabilities.iter().cloned().collect(),
        oxc_bytes: oxc_bytes_len,
        styles_bytes: styles.styles_json.len(),
        perceus_qualified_functions: qualified_count,
    }
}

fn format_ir_debug_summary(
    layout: &ModelLayout,
    ordered_modules: &[ModuleId],
    styles: &ProgramStyles,
    tx_out: &CompiledTransactions,
    view_out: &CompiledViews,
    fn_reports: &[PerceusFunctionReport],
    strict_mode: bool,
) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str(&format!(
        "// Perceus-UI v1 Direct IR Bundle (backend: optimized, strict: {strict_mode})\n"
    ));
    out.push_str(&format!("// schema: {}\n", layout.schema_hash));
    out.push_str(&format!(
        "// modules linked: {}, PackedStruct schemas: {}, numbered styles: {} ({} bytes styles.json)\n",
        ordered_modules.len(),
        layout.structs.len(),
        styles.record_count,
        styles.styles_json.len(),
    ));
    out.push_str("//\n// --- PackedStruct Schemas ---\n");
    for s in &layout.structs {
        let fields: Vec<String> = s
            .fields
            .iter()
            .map(|f| format!("{}: {:?}", f.name, f.ty))
            .collect();
        out.push_str(&format!(
            "//   struct #{:<2} {} {{ {} }}\n",
            s.id,
            s.original_name,
            fields.join(", ")
        ));
    }
    out.push_str("//\n// --- Transactions ---\n");
    for t in &tx_out.txs {
        out.push_str(&format!(
            "//   tx #{:<2} {:<24} -> {} (flat_slots={}, shapes=[{}])\n",
            t.tx_id,
            t.name,
            t.compiled_fn_name,
            t.flat_arg_slots,
            t.shapes_emitted.join(", ")
        ));
    }
    out.push_str("//\n// --- Specialized View Units ---\n");
    for c in &view_out.view_plan.to_component_slot_reports() {
        out.push_str(&format!(
            "//   unit {:<26} nodes={} nums={} vals={} cap=({},{}) loc=({},{}))\n",
            c.name,
            c.node_slots,
            c.num_slots,
            c.val_slots,
            c.cap_num_slots,
            c.cap_str_slots,
            c.loc_num_slots,
            c.loc_str_slots,
        ));
    }
    out.push_str("//\n// --- Perceus Ownership Reports ---\n");
    for r in fn_reports {
        if r.is_root {
            continue;
        }
        if r.declared_ownership != DeclaredOwnership::Inferred
            || r.granted_unique
            || r.borrow_args != 0
        {
            out.push_str(&format!(
                "//   fn {:<36} contract={:?} unique={}(tree={}) borrow=0x{:02x}(tree={}) packed_new={} packed_reuse={} spread={} array_ops={} escapes={}\n",
                r.function_name,
                r.declared_ownership,
                r.granted_unique,
                r.granted_tree_unique,
                r.borrow_args,
                r.granted_tree_borrow,
                r.packed_new,
                r.packed_reuse,
                r.reuse_spread,
                r.array_ops,
                r.subtree_object_escapes,
            ));
        }
    }
    out
}

fn resolve_line_col_span_in_module(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    fallback_file: &str,
    line_1based: u32,
    col_1based: u32,
) -> UiSpan {
    let target_line = line_1based.max(1) as usize;
    let target_col = col_1based.max(1) as usize;
    if let Some(m) = prog.modules.get(mod_id) {
        let src = m.raw_source.as_str();
        let mut cur_line = 1usize;
        let mut line_start = 0usize;
        for (idx, b) in src.bytes().enumerate() {
            if cur_line == target_line {
                break;
            }
            if b == b'\n' {
                cur_line += 1;
                line_start = idx + 1;
            }
        }
        if cur_line == target_line {
            let line_end = src[line_start..]
                .find('\n')
                .map_or(src.len(), |rel| line_start + rel);
            let mut col_off = 0usize;
            for (ci, (bi, _)) in src[line_start..line_end].char_indices().enumerate() {
                if ci + 1 == target_col {
                    col_off = bi;
                    break;
                }
                col_off = bi;
            }
            let byte_pos = (line_start + col_off).min(line_end);
            let end_pos = src[byte_pos..line_end]
                .chars()
                .next()
                .map_or(byte_pos, |ch| byte_pos + ch.len_utf8());
            return UiSpan::from_bytes(&m.logical_path, src, byte_pos, end_pos);
        }
        return UiSpan::point(&m.logical_path, line_1based, col_1based);
    }
    UiSpan::point(fallback_file, line_1based, col_1based)
}
