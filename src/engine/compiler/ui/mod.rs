//! Perceus-UI v1 Single-Frontend TSX Dialect Compiler Pipeline
//! (`docs/perceus-ui/design.md` `D9`, `D15`, `D17`–`D19`; `docs/perceus-ui/implementation.md`).
//!
//! Stages:
//! 1. Unified front-end `.tsx` / `.ts` parsing, JSX-to-IR hooks, `theme.ts` compile-time evaluation,
//!    and multi-module linking (`jsx`, `front_end`, `module_graph`)
//! 2. Model layout, `Shared<T>` islands, `C5` `PackedStruct` field reordering, and direct
//!    `StackFnBuilder` pure-borrowing codecs (`model`)
//! 3. Per-function read/write summaries, `D18` outlet crossings, `D19` borrow combinators,
//!    and call-graph purity (`summary`)
//! 4. Read-equivalence-class dirty-bit allocation & subtree dirty masks (`dirty`)
//! 5. Single `StyleCompiler::with_theme` `DCST` v2 compilation (`reference::compile_program_styles`, `style`)
//! 6. `D17` backend selection:
//!    - **Optimized Incremental Backend** (`tx`, `view`, `emitter`, `codegen`) when `0` speed findings,
//!      verified by the `PUI801` / `PUI802` Perceus ownership gate;
//!    - **True Reference Backend** (`reference::compile_reference_bundle`) when explicitly requested
//!      (Layer 3 differential) or in permissive mode with `>= 1` speed findings (`D17`).

pub(crate) mod codegen;
pub(crate) mod diag;
pub(crate) mod dirty;
pub(crate) mod emitter;
pub(in crate::engine::compiler) mod front_end;
pub(crate) mod jsx;
pub(crate) mod model;
pub(crate) mod module_graph;
pub(crate) mod reference;
pub(crate) mod report;
pub(crate) mod style;
pub(crate) mod summary;
pub(crate) mod tx;
pub(crate) mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::engine::api::image::is_script_image;
use crate::engine::compiler::ui::codegen::{AssembledUiArtifact, assemble_and_compile_oxc};
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiRuleClass, UiSeverity};
use crate::engine::compiler::ui::dirty::allocate_dirty_bits;
use crate::engine::compiler::ui::model::analyze_model;
use crate::engine::compiler::ui::module_graph::link_module_graph;
use crate::engine::compiler::ui::reference::{
    check_allowed_capabilities, compile_program_styles, compile_reference_bundle,
};
use crate::engine::compiler::ui::report::UiInspectReport;
use crate::engine::compiler::ui::summary::compute_summaries;
use crate::engine::compiler::ui::view::HostEncoding;

/// Default dirty-bit budget per mask domain (2 signed 31-bit SMI words = 62 equivalence classes).
pub const DEFAULT_DIRTY_BIT_BUDGET: usize = 62;

/// Internal pipeline configuration shared by `check`, `build`, and `build_reference`.
#[derive(Clone, Debug)]
pub(crate) struct PipelineConfig<'a> {
    pub packages_root: Option<&'a Path>,
    pub virtual_files: Option<&'a BTreeMap<PathBuf, String>>,
    pub strict_mode: bool,
    pub allowed_capabilities: Option<&'a BTreeSet<String>>,
    pub dirty_bit_budget: usize,
    pub host_encoding: HostEncoding,
    pub verify_perceus_ownership: bool,
    pub perceus_enabled: bool,
    pub dirty_bits_enabled: bool,
    pub use_reference_backend: bool,
}

/// Run static dialect checking (`PUI1xx`..`PUI8xx`) and Perceus ownership verification (`PUI801`).
pub(crate) fn run_check_pipeline(entry_path: &Path, cfg: &PipelineConfig<'_>) -> Vec<UiDiagnostic> {
    let (_artifact, diags) = run_full_pipeline(entry_path, cfg);
    diags
}

/// Run the complete Perceus-UI compilation pipeline (`D9`, `D15`, `D17`–`D19`).
pub(crate) fn run_full_pipeline(
    entry_path: &Path,
    cfg: &PipelineConfig<'_>,
) -> (Option<AssembledUiArtifact>, Vec<UiDiagnostic>) {
    let mut prog = link_module_graph(
        entry_path,
        cfg.packages_root,
        cfg.virtual_files,
        cfg.strict_mode,
    );
    if has_errors(&prog.diagnostics) {
        let mut d = prog.diagnostics;
        dedup_and_sort_diagnostics(&mut d);
        return (None, d);
    }

    let layout = analyze_model(&mut prog, cfg.strict_mode);
    let summaries = compute_summaries(
        &mut prog,
        &layout,
        cfg.strict_mode,
        cfg.allowed_capabilities,
    );
    check_allowed_capabilities(
        &mut prog,
        &summaries,
        cfg.allowed_capabilities,
        cfg.strict_mode,
    );
    let budget = if cfg.dirty_bit_budget == 0 {
        DEFAULT_DIRTY_BIT_BUDGET
    } else {
        cfg.dirty_bit_budget
    };
    let dirty = allocate_dirty_bits(&mut prog, &layout, &summaries, budget);
    let styles = compile_program_styles(&mut prog, cfg.strict_mode);

    if has_errors(&prog.diagnostics) {
        let mut d = prog.diagnostics;
        dedup_and_sort_diagnostics(&mut d);
        return (None, d);
    }

    // `D17` Backend Selection:
    // - Explicit Reference Backend (`build_ui_reference_entry`), OR
    // - Permissive mode (`!cfg.strict_mode`) with `>= 1` `UiRuleClass::Speed` finding:
    //   run the whole application on the Reference Backend (`Implementation §2.11`) while
    //   reporting every speed finding.
    let has_speed_findings = prog
        .diagnostics
        .iter()
        .any(|d| d.rule_class == UiRuleClass::Speed);

    let artifact = if cfg.use_reference_backend || (!cfg.strict_mode && has_speed_findings) {
        compile_reference_bundle(
            &mut prog,
            &layout,
            &summaries,
            &dirty,
            &styles,
            cfg.strict_mode,
            false,
        )
    } else {
        let opt = assemble_and_compile_oxc(
            &mut prog,
            &layout,
            &summaries,
            &dirty,
            &styles,
            cfg.host_encoding,
            cfg.strict_mode,
            cfg.verify_perceus_ownership,
            cfg.perceus_enabled,
            cfg.dirty_bits_enabled,
        );
        // In permissive mode, if `PUI801` or `PUI802` emitted a `Speed` finding during AOT
        // lowering/verification (without any `Meaning` error), fall back cleanly to the
        // Reference Backend by re-parsing from `raw_source`!
        if opt.is_none() && !cfg.strict_mode && !has_errors(&prog.diagnostics) {
            compile_reference_bundle(
                &mut prog,
                &layout,
                &summaries,
                &dirty,
                &styles,
                cfg.strict_mode,
                true,
            )
        } else {
            opt
        }
    };

    let mut diags = prog.diagnostics;
    dedup_and_sort_diagnostics(&mut diags);
    if has_errors(&diags) {
        (None, diags)
    } else {
        (artifact, diags)
    }
}

fn has_errors(diags: &[UiDiagnostic]) -> bool {
    diags.iter().any(|d| d.severity == UiSeverity::Error)
}

fn dedup_and_sort_diagnostics(diags: &mut Vec<UiDiagnostic>) {
    diags.sort_by(|a, b| {
        a.span
            .file
            .cmp(&b.span.file)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
            .then(a.code.cmp(&b.code))
    });
    diags.dedup_by(|a, b| {
        a.code == b.code
            && a.span.file == b.span.file
            && a.span.start_line == b.span.start_line
            && a.span.start_col == b.span.start_col
    });
}

/// Inspect compiled `.oxc` and `DCST` (`styles.bin`) bundle artifacts (`qjsc ui inspect`).
pub(crate) fn inspect_artifacts(
    oxc_bytes: &[u8],
    styles_bin: &[u8],
    app_manifest_json: Option<&str>,
) -> Result<UiInspectReport, String> {
    let oxc_valid = is_script_image(oxc_bytes);
    if !oxc_valid {
        return Err("Invalid `.oxc` bytecode image: missing OXBC magic header".to_owned());
    }
    let dcst_summary = style::inspect_style_table(styles_bin)
        .map_err(|err| format!("Invalid `styles.bin`: {err}"))?;
    let dcst_version = dcst_summary.version;
    let style_record_count = dcst_summary.record_count as u32;

    let mut schema_hash = String::new();
    let mut required_capabilities = Vec::new();
    let mut transaction_count = 0usize;
    let component_count = 0usize;

    if let Some(manifest) = app_manifest_json {
        if let Some(s) = extract_json_string_field(manifest, "\"schema\":\"") {
            schema_hash = s;
        }
        if let Some(caps_block) = extract_json_bracket_block(manifest, "\"capabilities\":[", ']') {
            for part in caps_block.split(',') {
                let t = part.trim().trim_matches('"');
                if !t.is_empty() {
                    required_capabilities.push(t.to_owned());
                }
            }
        }
        if let Some(tx_block) = extract_json_bracket_block(manifest, "\"transactions\":[", ']') {
            transaction_count = tx_block.matches("\"id\":").count();
        }
    }

    Ok(UiInspectReport {
        schema_hash,
        oxc_bytes: oxc_bytes.len(),
        oxc_valid,
        styles_bytes: styles_bin.len(),
        dcst_valid: true,
        dcst_version,
        style_record_count,
        required_capabilities,
        transaction_count,
        component_count,
    })
}

fn extract_json_string_field(json: &str, needle: &str) -> Option<String> {
    let pos = json.find(needle)?;
    let rest = &json[pos + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn extract_json_bracket_block<'a>(json: &'a str, needle: &str, close: char) -> Option<&'a str> {
    let pos = json.find(needle)?;
    let rest = &json[pos + needle.len()..];
    let end = rest.find(close)?;
    Some(&rest[..end])
}
