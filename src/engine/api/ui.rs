//! Public Rust entry points of the Perceus-UI v1 compiler (`qjsc ui check`,
//! `qjsc ui build`, `qjsc ui inspect`, reference backend, and differential generator).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub use crate::engine::compiler::ui::diag::{
    UiDiagnostic, UiFixEdit, UiRelatedSpan, UiSeverity, UiSpan, diagnostics_to_json,
};
pub use crate::engine::compiler::ui::dirty::MergedDirtyClass;
pub use crate::engine::compiler::ui::reference::{
    RandomUiCase, RandomUiStep, generate_random_ui_case,
};
pub use crate::engine::compiler::ui::report::{
    ComponentSlotReport, DirtyClassReport, DirtyDomainReport, TxReportEntry, UiBuildReport,
    UiInspectReport,
};
pub use crate::engine::compiler::ui::tx::{CopyingArrayOpRecord, SplitFunctionRecord};
pub use crate::engine::compiler::ui::view::HostEncoding;

use crate::engine::compiler::ui::{
    DEFAULT_DIRTY_BIT_BUDGET, PipelineConfig, inspect_artifacts, run_check_pipeline,
    run_full_pipeline,
};

/// Options controlling static Perceus-UI dialect checking (`check_ui_entry`).
#[derive(Clone, Debug)]
pub struct UiCheckOptions {
    /// Optional root directory containing `"perceus-ui"` packages; falls back to embedded prelude when `None`.
    pub packages_root: Option<PathBuf>,
    /// Optional in-memory virtual file map (`path -> source`) overriding filesystem reads.
    pub virtual_files: Option<BTreeMap<PathBuf, String>>,
    /// Reject non-replayable escape hatches such as `fx.run(...)` (`PUI601`). Enabled by default.
    pub strict_mode: bool,
    /// Optional whitelist of target host capabilities; any undeclared capability triggers `PUI620`.
    pub allowed_capabilities: Option<BTreeSet<String>>,
    /// Maximum dirty-bit equivalence classes per mask domain before merging (`PUI810` warning; default `62`).
    pub dirty_bit_budget: usize,
}

impl Default for UiCheckOptions {
    fn default() -> Self {
        Self {
            packages_root: None,
            virtual_files: None,
            strict_mode: true,
            allowed_capabilities: None,
            dirty_bit_budget: DEFAULT_DIRTY_BIT_BUDGET,
        }
    }
}

/// Options controlling full Perceus-UI compilation (`build_ui_entry` / `build_ui_reference_entry`).
#[derive(Clone, Debug)]
pub struct UiBuildOptions {
    pub check: UiCheckOptions,
    /// Host UI call encoding (`HostEncoding::Direct` or `HostEncoding::CommandBuffer`).
    pub host_encoding: HostEncoding,
    /// Enforce `PUI801` Perceus ownership qualification on every generated step and view function.
    pub verify_perceus_ownership: bool,
    /// Enable Perceus ownership reuse, SROA, and `PackedStruct` lowering in bytecode emission
    /// (defaults to `true`; set to `false` for Layer 4 Perceus-ON vs Perceus-OFF differential testing).
    pub perceus_enabled: bool,
}

impl Default for UiBuildOptions {
    fn default() -> Self {
        Self {
            check: UiCheckOptions::default(),
            host_encoding: HostEncoding::Direct,
            verify_perceus_ownership: true,
            perceus_enabled: true,
        }
    }
}

/// Complete compiled artifacts produced by `build_ui_entry` / `build_ui_reference_entry`.
#[derive(Clone, Debug)]
pub struct UiBuildProducts {
    /// Precompiled Oxide bytecode image (`.oxc`).
    pub oxc_bytes: Vec<u8>,
    /// Generated TypeScript bundle source (for `--emit-ts` debugging and inspection).
    pub generated_ts_debug: String,
    /// Compiled `DCST` v2 binary style table (`styles.bin`).
    pub styles_bin: Vec<u8>,
    /// JSON style & image resource manifest (`style-manifest.json`).
    pub style_manifest_json: String,
    /// JSON application manifest (`version`, `schema`, `capabilities`, `transactions`).
    pub app_manifest_json: String,
    /// Machine-readable and human-readable Build Report (`--report`).
    pub build_report: UiBuildReport,
    /// Non-error warnings (such as `PUI810` merged dirty-bit classes) emitted during build.
    pub diagnostics: Vec<UiDiagnostic>,
}

/// Check a Perceus-UI `.tsx` entry point and all reachable modules for dialect, type,
/// ownership, purity, style, capability, and Perceus qualification diagnostics (`PUI1xx`..`PUI8xx`).
#[must_use]
pub fn check_ui_entry(entry_path: &Path, options: &UiCheckOptions) -> Vec<UiDiagnostic> {
    let cfg = PipelineConfig {
        packages_root: options.packages_root.as_deref(),
        virtual_files: options.virtual_files.as_ref(),
        strict_mode: options.strict_mode,
        allowed_capabilities: options.allowed_capabilities.as_ref(),
        dirty_bit_budget: options.dirty_bit_budget,
        host_encoding: HostEncoding::Direct,
        verify_perceus_ownership: true,
        perceus_enabled: true,
        use_reference_backend: false,
    };
    run_check_pipeline(entry_path, &cfg)
}

/// Compile a Perceus-UI `.tsx` entry point using the **Optimized Incremental Backend**
/// into `.oxc` bytecode, `DCST` binary styles, manifests, and a Build Report.
pub fn build_ui_entry(
    entry_path: &Path,
    options: &UiBuildOptions,
) -> Result<UiBuildProducts, Vec<UiDiagnostic>> {
    let cfg = PipelineConfig {
        packages_root: options.check.packages_root.as_deref(),
        virtual_files: options.check.virtual_files.as_ref(),
        strict_mode: options.check.strict_mode,
        allowed_capabilities: options.check.allowed_capabilities.as_ref(),
        dirty_bit_budget: options.check.dirty_bit_budget,
        host_encoding: options.host_encoding,
        verify_perceus_ownership: options.verify_perceus_ownership && options.perceus_enabled,
        perceus_enabled: options.perceus_enabled,
        use_reference_backend: false,
    };
    let (artifact_opt, diags) = run_full_pipeline(entry_path, &cfg);
    let Some(art) = artifact_opt else {
        return Err(diags);
    };
    Ok(UiBuildProducts {
        oxc_bytes: art.oxc_bytes,
        generated_ts_debug: art.generated_ts_debug,
        styles_bin: art.styles_bin,
        style_manifest_json: art.style_manifest_json,
        app_manifest_json: art.app_manifest_json,
        build_report: art.build_report,
        diagnostics: diags,
    })
}

/// Compile a Perceus-UI `.tsx` entry point using the **Naive Full-Rebuild Reference Backend**
/// (no dirty-bit gating, no `NUMS` slot caching, no region/LIS reconciliation) for Layer 3
/// frame-by-frame scene checksum differential verification.
pub fn build_ui_reference_entry(
    entry_path: &Path,
    options: &UiBuildOptions,
) -> Result<UiBuildProducts, Vec<UiDiagnostic>> {
    let cfg = PipelineConfig {
        packages_root: options.check.packages_root.as_deref(),
        virtual_files: options.check.virtual_files.as_ref(),
        strict_mode: options.check.strict_mode,
        allowed_capabilities: options.check.allowed_capabilities.as_ref(),
        dirty_bit_budget: options.check.dirty_bit_budget,
        host_encoding: HostEncoding::Direct,
        verify_perceus_ownership: options.verify_perceus_ownership && options.perceus_enabled,
        perceus_enabled: options.perceus_enabled,
        use_reference_backend: true,
    };
    let (artifact_opt, diags) = run_full_pipeline(entry_path, &cfg);
    let Some(art) = artifact_opt else {
        return Err(diags);
    };
    Ok(UiBuildProducts {
        oxc_bytes: art.oxc_bytes,
        generated_ts_debug: art.generated_ts_debug,
        styles_bin: art.styles_bin,
        style_manifest_json: art.style_manifest_json,
        app_manifest_json: art.app_manifest_json,
        build_report: art.build_report,
        diagnostics: diags,
    })
}

/// Validate and summarize compiled `.oxc` and `styles.bin` (`DCST`) bundle products (`qjsc ui inspect`).
pub fn inspect_ui_products(
    oxc_bytes: &[u8],
    styles_bin: &[u8],
    app_manifest_json: Option<&str>,
) -> Result<UiInspectReport, String> {
    inspect_artifacts(oxc_bytes, styles_bin, app_manifest_json)
}
