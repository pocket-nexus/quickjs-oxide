//! Perceus-UI v1 TSX dialect compiler pipeline (`docs/perceus-ui/implementation.md`).
//!
//! Stages:
//! 1. Native front-end `.tsx` / `.ts` parsing & multi-module linking (`jsx`, `ast`, `module_graph`)
//! 2. Model layout, `PackedStruct` reordering & pure-borrowing codecs (`model`)
//! 3. Per-function read/write summaries & call-graph purity (`summary`)
//! 4. Read-equivalence-class dirty-bit allocation & subtree dirty masks (`dirty`)
//! 5. Transaction & dense `step(model)` lowering (`tx`)
//! 6. Incremental view, hoisted handler, region, Tailwind/`DCST` style & subscription lowering
//!    (`view`, `style`), naive full-rebuild reference backend (`reference`), and unified `.oxc`
//!    bytecode assembly with `PUI801` Perceus ownership verification (`codegen`, `report`).

pub(crate) mod ast;
pub(crate) mod codegen;
pub(crate) mod diag;
pub(crate) mod dirty;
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
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiSeverity};
use crate::engine::compiler::ui::dirty::allocate_dirty_bits;
use crate::engine::compiler::ui::model::analyze_model;
use crate::engine::compiler::ui::module_graph::link_module_graph;
use crate::engine::compiler::ui::reference::compile_reference_views;
use crate::engine::compiler::ui::report::UiInspectReport;
use crate::engine::compiler::ui::summary::compute_summaries;
use crate::engine::compiler::ui::tx::compile_transactions;
use crate::engine::compiler::ui::view::{HostEncoding, compile_views};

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
    pub use_reference_backend: bool,
}

/// Run static dialect checking (`PUI1xx`..`PUI8xx`) without emitting final `.oxc` bytes
/// when errors are found; when clean, also runs the `PUI801` Perceus ownership gate!
pub(crate) fn run_check_pipeline(entry_path: &Path, cfg: &PipelineConfig<'_>) -> Vec<UiDiagnostic> {
    let (_artifact, diags) = run_full_pipeline(entry_path, cfg);
    diags
}

/// Run the complete 6-stage Perceus-UI compilation pipeline.
pub(crate) fn run_full_pipeline(
    entry_path: &Path,
    cfg: &PipelineConfig<'_>,
) -> (Option<AssembledUiArtifact>, Vec<UiDiagnostic>) {
    let mut prog = link_module_graph(entry_path, cfg.packages_root, cfg.virtual_files);
    if has_errors(&prog.diagnostics) {
        let mut d = prog.diagnostics;
        dedup_and_sort_diagnostics(&mut d);
        return (None, d);
    }

    let layout = analyze_model(&mut prog);
    let summaries = compute_summaries(&mut prog, &layout);
    let budget = if cfg.dirty_bit_budget == 0 {
        DEFAULT_DIRTY_BIT_BUDGET
    } else {
        cfg.dirty_bit_budget
    };
    let dirty = allocate_dirty_bits(&mut prog, &layout, &summaries, budget);
    let tx_out = compile_transactions(
        &mut prog,
        &layout,
        &summaries,
        &dirty,
        cfg.strict_mode,
        cfg.allowed_capabilities,
    );

    let view_out = if cfg.use_reference_backend {
        compile_reference_views(
            &mut prog,
            &layout,
            &summaries,
            &dirty,
            &tx_out,
            cfg.allowed_capabilities,
        )
    } else {
        compile_views(
            &mut prog,
            &layout,
            &summaries,
            &dirty,
            &tx_out,
            cfg.host_encoding,
            cfg.allowed_capabilities,
        )
    };

    if has_errors(&prog.diagnostics) {
        let mut d = prog.diagnostics;
        dedup_and_sort_diagnostics(&mut d);
        return (None, d);
    }

    let artifact = assemble_and_compile_oxc(
        &mut prog,
        &layout,
        &dirty,
        &tx_out,
        &view_out,
        if cfg.use_reference_backend {
            HostEncoding::Direct
        } else {
            cfg.host_encoding
        },
        cfg.verify_perceus_ownership,
        cfg.perceus_enabled,
    );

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
    if styles_bin.len() < 12 || &styles_bin[0..4] != b"DCST" {
        return Err("Invalid `styles.bin`: missing `DCST` magic header".to_owned());
    }
    let dcst_version = u16::from_le_bytes([styles_bin[4], styles_bin[5]]);
    let style_record_count =
        u32::from_le_bytes([styles_bin[8], styles_bin[9], styles_bin[10], styles_bin[11]]);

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
