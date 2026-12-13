//! Public Rust entry points of the Perceus-UI v1 compiler (`qjsc ui check`,
//! `qjsc ui build`, `qjsc ui inspect`, Reference Backend, scripted smoke/differential
//! runner, live app replacement, and differential generator).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub use crate::engine::compiler::ui::diag::{
    UiDiagnostic, UiDiagnosticKind, UiFixEdit, UiRelatedSpan, UiSeverity, UiSpan,
    diagnostics_to_json,
};
pub use crate::engine::compiler::ui::dirty::MergedDirtyClass;
pub use crate::engine::compiler::ui::reference::{
    RandomUiCase, RandomUiStep, generate_random_ui_case,
};
pub use crate::engine::compiler::ui::report::{
    ComponentSlotReport, CopyingArrayOpRecord, CrossingReportEntry, DirtyClassReport,
    DirtyDomainReport, OrdinaryCallReportEntry, SplitFunctionRecord, TxReportEntry, UiBuildReport,
    UiInspectReport,
};
pub use crate::engine::compiler::ui::style::{
    ClassSegment, EnumeratedClassCombination, NumberedStyleEntry, NumberedStyles, StyleDiagnostic,
    StyleDiagnosticCode, StyleLocation, StyleNumberer, StyleVocabulary, StylesJsonSummary,
    canonicalize_class_tokens, encode_styles_json, inspect_styles_json,
};
pub use crate::engine::compiler::ui::view::HostEncoding;
pub use oxide_core::ui_host;
use oxide_core::ui_host::UiBackend;

use crate::engine::compiler::ui::diag::push_json_escaped;
use crate::engine::compiler::ui::{
    DEFAULT_DIRTY_BIT_BUDGET, PipelineConfig, inspect_artifacts, run_check_pipeline,
    run_full_pipeline,
};

/// Options controlling Perceus-UI checking (`check_ui_entry`).
#[derive(Clone, Debug)]
pub struct UiCheckOptions {
    /// Optional root directory containing `"perceus-ui"` packages; falls back to embedded prelude when `None`.
    pub packages_root: Option<PathBuf>,
    /// Optional in-memory virtual file map (`path -> source`) overriding filesystem reads.
    pub virtual_files: Option<BTreeMap<PathBuf, String>>,
    /// Enforce findings as errors (`D17`). When `false` (permissive), findings are listed as warnings.
    pub strict_mode: bool,
    /// Optional whitelist of target host capabilities; any undeclared capability triggers `PUI620`.
    pub allowed_capabilities: Option<BTreeSet<String>>,
    /// Optional PocketJS class-name vocabulary data file for early `PUI503` checks (`D11`).
    pub style_vocabulary: Option<StyleVocabulary>,
    /// Maximum dirty-bit equivalence classes per mask domain before merging (`PUI810` note; default `62`).
    pub dirty_bit_budget: usize,
}

impl Default for UiCheckOptions {
    fn default() -> Self {
        Self {
            packages_root: None,
            virtual_files: None,
            strict_mode: true,
            allowed_capabilities: None,
            style_vocabulary: None,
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
    /// Enable dirty-mask early-out guards on `patch` and `<For>` regions (defaults to `true`;
    /// set to `false` by `qjsc ui build --no-dirty-bits` for ablation benchmarking).
    pub dirty_bits_enabled: bool,
}

impl Default for UiBuildOptions {
    fn default() -> Self {
        Self {
            check: UiCheckOptions::default(),
            host_encoding: HostEncoding::Direct,
            verify_perceus_ownership: true,
            perceus_enabled: true,
            dirty_bits_enabled: true,
        }
    }
}

/// Complete compiled artifacts produced by `build_ui_entry` / `build_ui_reference_entry`.
#[derive(Clone, Debug)]
pub struct UiBuildProducts {
    /// Precompiled Oxide bytecode image (`.oxc`).
    pub oxc_bytes: Vec<u8>,
    /// Human-readable direct IR & Perceus ownership summary (`--print-ir` / `--emit-ts`).
    pub generated_ts_debug: String,
    /// Numbered class-name list with source locations and static images (`styles.json`, `D11`).
    pub styles_json: String,
    /// JSON application manifest (`version`, `schema`, `backend`, `strict`, `capabilities`, `transactions`).
    pub app_manifest_json: String,
    /// Machine-readable and human-readable Build Report (`--report`).
    pub build_report: UiBuildReport,
    /// Non-error diagnostics (findings in permissive mode and notes) emitted during build.
    pub diagnostics: Vec<UiDiagnostic>,
}

/// Check a Perceus-UI `.tsx` entry point and all reachable modules for errors, findings, and notes (`PUI1xx`..`PUI8xx`).
#[must_use]
pub fn check_ui_entry(entry_path: &Path, options: &UiCheckOptions) -> Vec<UiDiagnostic> {
    let cfg = PipelineConfig {
        packages_root: options.packages_root.as_deref(),
        virtual_files: options.virtual_files.as_ref(),
        strict_mode: options.strict_mode,
        allowed_capabilities: options.allowed_capabilities.as_ref(),
        style_vocabulary: options.style_vocabulary.as_ref(),
        dirty_bit_budget: options.dirty_bit_budget,
        host_encoding: HostEncoding::Direct,
        verify_perceus_ownership: true,
        perceus_enabled: true,
        dirty_bits_enabled: true,
        use_reference_backend: false,
    };
    run_check_pipeline(entry_path, &cfg)
}

/// Compile a Perceus-UI `.tsx` entry point (`D11`, `D17`).
pub fn build_ui_entry(
    entry_path: &Path,
    options: &UiBuildOptions,
) -> Result<UiBuildProducts, Vec<UiDiagnostic>> {
    let cfg = PipelineConfig {
        packages_root: options.check.packages_root.as_deref(),
        virtual_files: options.check.virtual_files.as_ref(),
        strict_mode: options.check.strict_mode,
        allowed_capabilities: options.check.allowed_capabilities.as_ref(),
        style_vocabulary: options.check.style_vocabulary.as_ref(),
        dirty_bit_budget: options.check.dirty_bit_budget,
        host_encoding: options.host_encoding,
        verify_perceus_ownership: options.verify_perceus_ownership && options.perceus_enabled,
        perceus_enabled: options.perceus_enabled,
        dirty_bits_enabled: options.dirty_bits_enabled,
        use_reference_backend: false,
    };
    let (artifact_opt, diags) = run_full_pipeline(entry_path, &cfg);
    let Some(art) = artifact_opt else {
        return Err(diags);
    };
    Ok(UiBuildProducts {
        oxc_bytes: art.oxc_bytes,
        generated_ts_debug: art.generated_ts_debug,
        styles_json: art.styles_json,
        app_manifest_json: art.app_manifest_json,
        build_report: art.build_report,
        diagnostics: diags,
    })
}

/// Compile a Perceus-UI `.tsx` entry point explicitly onto the **Reference Backend**
/// (`Implementation §2.11`) for Layer 3 frame-by-frame scene checksum differential testing.
pub fn build_ui_reference_entry(
    entry_path: &Path,
    options: &UiBuildOptions,
) -> Result<UiBuildProducts, Vec<UiDiagnostic>> {
    let cfg = PipelineConfig {
        packages_root: options.check.packages_root.as_deref(),
        virtual_files: options.check.virtual_files.as_ref(),
        strict_mode: options.check.strict_mode,
        allowed_capabilities: options.check.allowed_capabilities.as_ref(),
        style_vocabulary: options.check.style_vocabulary.as_ref(),
        dirty_bit_budget: options.check.dirty_bit_budget,
        host_encoding: HostEncoding::Direct,
        verify_perceus_ownership: false,
        perceus_enabled: options.perceus_enabled,
        dirty_bits_enabled: options.dirty_bits_enabled,
        use_reference_backend: true,
    };
    let (artifact_opt, diags) = run_full_pipeline(entry_path, &cfg);
    let Some(art) = artifact_opt else {
        return Err(diags);
    };
    Ok(UiBuildProducts {
        oxc_bytes: art.oxc_bytes,
        generated_ts_debug: art.generated_ts_debug,
        styles_json: art.styles_json,
        app_manifest_json: art.app_manifest_json,
        build_report: art.build_report,
        diagnostics: diags,
    })
}

/// Validate and summarize compiled `.oxc` and `styles.json` build products (`qjsc ui inspect`).
pub fn inspect_ui_products(
    oxc_bytes: &[u8],
    styles_json: Option<&str>,
    app_manifest_json: Option<&str>,
) -> Result<UiInspectReport, String> {
    inspect_artifacts(oxc_bytes, styles_json, app_manifest_json)
}

/// Summary of an automated headless Protocol v1 smoke & Layer 3 differential run (`qjsc ui test`).
#[derive(Clone, Debug)]
pub struct HeadlessSmokeOutcome {
    pub schema: String,
    pub mount_checksum: u64,
    pub final_checksum: u64,
    pub frames_run: usize,
    pub idle_frames_skipped: usize,
    pub host_ops: u64,
    pub gc_collections: u64,
    pub encoded_model: String,
}

fn canonicalize_json(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;

    fn skip_ws(b: &[u8], pos: &mut usize) {
        while *pos < b.len() && matches!(b[*pos], b' ' | b'\t' | b'\r' | b'\n') {
            *pos += 1;
        }
    }

    fn parse_str(b: &[u8], pos: &mut usize) -> Result<String, String> {
        let start = *pos;
        if b.get(*pos) != Some(&b'"') {
            return Err(format!("expected '\"' at byte {start}"));
        }
        *pos += 1;
        while *pos < b.len() {
            match b[*pos] {
                b'\\' => {
                    *pos += 2;
                }
                b'"' => {
                    *pos += 1;
                    return Ok(std::str::from_utf8(&b[start..*pos])
                        .map_err(|e| e.to_string())?
                        .to_owned());
                }
                _ => *pos += 1,
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_val(b: &[u8], pos: &mut usize) -> Result<String, String> {
        skip_ws(b, pos);
        match b.get(*pos).copied() {
            Some(b'"') => parse_str(b, pos),
            Some(b'{') => {
                *pos += 1;
                skip_ws(b, pos);
                let mut entries: Vec<(String, String)> = Vec::new();
                if b.get(*pos) != Some(&b'}') {
                    loop {
                        skip_ws(b, pos);
                        let key = parse_str(b, pos)?;
                        skip_ws(b, pos);
                        if b.get(*pos) != Some(&b':') {
                            return Err(format!("expected ':' at byte {}", *pos));
                        }
                        *pos += 1;
                        let val = parse_val(b, pos)?;
                        entries.push((key, val));
                        skip_ws(b, pos);
                        if b.get(*pos) == Some(&b',') {
                            *pos += 1;
                        } else {
                            break;
                        }
                    }
                }
                if b.get(*pos) != Some(&b'}') {
                    return Err(format!("expected '}}' at byte {}", *pos));
                }
                *pos += 1;
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                let mut out = String::from("{");
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(k);
                    out.push(':');
                    out.push_str(v);
                }
                out.push('}');
                Ok(out)
            }
            Some(b'[') => {
                *pos += 1;
                skip_ws(b, pos);
                let mut out = String::from("[");
                let mut first = true;
                if b.get(*pos) != Some(&b']') {
                    loop {
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        out.push_str(&parse_val(b, pos)?);
                        skip_ws(b, pos);
                        if b.get(*pos) == Some(&b',') {
                            *pos += 1;
                        } else {
                            break;
                        }
                    }
                }
                if b.get(*pos) != Some(&b']') {
                    return Err(format!("expected ']' at byte {}", *pos));
                }
                *pos += 1;
                out.push(']');
                Ok(out)
            }
            Some(b't') if b[*pos..].starts_with(b"true") => {
                *pos += 4;
                Ok("true".to_owned())
            }
            Some(b'f') if b[*pos..].starts_with(b"false") => {
                *pos += 5;
                Ok("false".to_owned())
            }
            Some(b'n') if b[*pos..].starts_with(b"null") => {
                *pos += 4;
                Ok("null".to_owned())
            }
            Some(b'-' | b'0'..=b'9') => {
                let start = *pos;
                while *pos < b.len()
                    && matches!(b[*pos], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                {
                    *pos += 1;
                }
                Ok(std::str::from_utf8(&b[start..*pos])
                    .map_err(|e| e.to_string())?
                    .to_owned())
            }
            other => Err(format!("unexpected JSON token {other:?} at byte {}", *pos)),
        }
    }

    let out = parse_val(bytes, &mut pos)?;
    skip_ws(bytes, &mut pos);
    if pos != bytes.len() {
        return Err(format!("trailing JSON bytes at {pos}"));
    }
    Ok(out)
}

fn models_equal_json(opt_m: &str, ref_m: &str) -> bool {
    if opt_m == ref_m {
        return true;
    }
    match (canonicalize_json(opt_m), canonicalize_json(ref_m)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn boot_oxc_driver(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    viewport: (i32, i32),
    tick_hz: u32,
) -> Result<
    (
        oxide_core::Runtime,
        ui_host::LinearAppDriver<ui_host::TreeUiHost>,
    ),
    String,
> {
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default())
        .map_err(|e| format!("failed to create core runtime: {e:?}"))?;
    let host = ui_host::TreeUiHost::with_viewport(viewport.0, viewport.1);
    let mut driver = ui_host::LinearAppDriver::with_config(host, viewport, tick_hz);
    driver
        .install(&mut runtime)
        .map_err(|e| format!("failed to install globalThis.ui: {e}"))?;
    // Let the app select the rollback mechanism. AOT requests a host clone,
    // while the reference kernel snapshots each transaction independently.
    // Wrapping both in a frame-wide rollback would hide multi-message failures.
    let ui = runtime
        .get_str(runtime.global_object(), "ui")
        .map_err(|_| "failed to read test UI host")?
        .as_object()
        .ok_or("missing test UI host")?;
    if !runtime
        .set_str(ui, "__pui_devAtomic", oxide_core::Value::bool(true))
        .map_err(|_| "failed to configure atomic test transactions")?
    {
        return Err("test host rejected atomic transactions".into());
    }
    if let Some(dcst) = styles_bin {
        driver
            .backend_mut()
            .load_styles(dcst)
            .map_err(|e| format!("failed to load DCST styles: {e}"))?;
    }
    match runtime.run_image(oxc_bytes) {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => {
            return Err(
                "application image threw an uncaught exception during evaluation".to_owned(),
            );
        }
        Err(e) => return Err(format!("failed to decode OXBC image: {e}")),
    }
    runtime
        .run_jobs()
        .map_err(|_| "promise job failed after evaluating application image".to_owned())?;
    driver
        .mount(&mut runtime)
        .map_err(|e| format!("Protocol v1 mount failed: {e}"))?;
    Ok((runtime, driver))
}

fn compare_frame(
    rt: &mut oxide_core::Runtime,
    drv: &mut ui_host::LinearAppDriver<ui_host::TreeUiHost>,
    rrt: &mut oxide_core::Runtime,
    rdrv: &mut ui_host::LinearAppDriver<ui_host::TreeUiHost>,
    at: &str,
) -> Result<String, String> {
    let opt = drv
        .capture_replacement_snapshot(rt)
        .map_err(|e| format!("optimized snapshot failed at {at}: {e}"))?;
    let reference = rdrv
        .capture_replacement_snapshot(rrt)
        .map_err(|e| format!("reference snapshot failed at {at}: {e}"))?;
    // A kernel with no buffers may omit the workspace hooks altogether.
    let opt_ws = opt.workspaces_json.as_deref().unwrap_or("[]");
    let ref_ws = reference.workspaces_json.as_deref().unwrap_or("[]");
    let opt_ck = drv.scene_checksum();
    let ref_ck = rdrv.scene_checksum();
    if opt_ck != ref_ck
        || !models_equal_json(&opt.encoded_model, &reference.encoded_model)
        || !models_equal_json(opt_ws, ref_ws)
    {
        return Err(format!(
            "Layer 3 differential mismatch at {at}: optimized=0x{opt_ck:016x} vs reference=0x{ref_ck:016x}\nopt_model={}\nref_model={}\nopt_workspaces={opt_ws}\nref_workspaces={ref_ws}\n--- OPTIMIZED ---\n{}--- REFERENCE ---\n{}",
            opt.encoded_model,
            reference.encoded_model,
            drv.backend().debug_dump(),
            rdrv.backend().debug_dump()
        ));
    }
    Ok(opt.encoded_model)
}

/// Run a compiled `.oxc` image on [`ui_host::TreeUiHost`] for `frames` scripted ticks, optionally
/// comparing frame-by-frame against a `reference_oxc` image (Layer 3 semantic differential).
pub fn run_headless_oxc_smoke(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    reference_oxc: Option<&[u8]>,
    frames: usize,
) -> Result<HeadlessSmokeOutcome, String> {
    let viewport = (ui_host::DEFAULT_VIEWPORT_W, ui_host::DEFAULT_VIEWPORT_H);
    let tick_hz = ui_host::DEFAULT_TICK_HZ;
    let (mut rt, mut drv) = boot_oxc_driver(oxc_bytes, styles_bin, viewport, tick_hz)?;
    let mut ref_pair = match reference_oxc {
        Some(ref_bytes) => Some(boot_oxc_driver(ref_bytes, styles_bin, viewport, tick_hz)?),
        None => None,
    };

    let mount_checksum = drv.scene_checksum();
    let mut last_model = match &mut ref_pair {
        Some((rrt, rdrv)) => Some(compare_frame(&mut rt, &mut drv, rrt, rdrv, "mount")?),
        None => None,
    };

    let gc_before = rt.telemetry().gc_collections;
    let mut idle_skipped = 0usize;
    for step in 1..=frames {
        let tick = step as u64;
        let buttons = match step % 10 {
            3 => 0x0100, // PocketJS BTN.LTRIGGER ("A" / StopWatch KEYA)
            7 => 0x0200, // PocketJS BTN.RTRIGGER ("B" / StopWatch KEYB)
            _ => 0,
        };
        let input = if buttons != 0 {
            ui_host::TickInput::buttons(tick, buttons)
        } else {
            ui_host::TickInput::idle(tick)
        };
        let out = drv
            .tick(&mut rt, input.clone())
            .map_err(|e| format!("tick {tick} failed: {e}"))?;
        if out.skipped_idle {
            idle_skipped += 1;
        }

        if let Some((rrt, rdrv)) = &mut ref_pair {
            let ref_out = rdrv
                .tick(rrt, input)
                .map_err(|e| format!("reference tick {tick} failed: {e}"))?;
            if (
                out.step_error.is_some(),
                out.recovered_from_error,
                out.view_error.is_some(),
            ) != (
                ref_out.step_error.is_some(),
                ref_out.recovered_from_error,
                ref_out.view_error.is_some(),
            ) {
                return Err(format!(
                    "Layer 3 differential outcome mismatch at tick {tick}: optimized={out:?} vs reference={ref_out:?}"
                ));
            }
            last_model = Some(compare_frame(
                &mut rt,
                &mut drv,
                rrt,
                rdrv,
                &format!("tick {tick}"),
            )?);
        }
    }

    let gc_after = rt.telemetry().gc_collections;
    let final_checksum = drv.scene_checksum();
    let host_ops = drv.host_op_count();
    let schema = drv.schema().to_owned();
    let encoded_model = match last_model {
        Some(model) => model,
        None => drv
            .encode_model(&mut rt)
            .map_err(|e| format!("encode_model failed: {e}"))?,
    };
    drv.reload_model(&mut rt, &encoded_model)
        .map_err(|e| format!("reload_model round-trip failed for {encoded_model}: {e}"))?;
    drv.teardown(&mut rt);
    if let Some((mut rrt, mut rdrv)) = ref_pair {
        rdrv.teardown(&mut rrt);
    }

    Ok(HeadlessSmokeOutcome {
        schema,
        mount_checksum,
        final_checksum,
        frames_run: frames,
        idle_frames_skipped: idle_skipped,
        host_ops,
        gc_collections: gc_after.saturating_sub(gc_before),
        encoded_model,
    })
}

/// Detailed result of one `qjsc ui dev` reload & execution cycle (`Quality & Tooling §3–§4`).
#[derive(Clone, Debug)]
pub struct DevReloadOutcome {
    pub schema: String,
    pub disposition: ui_host::ReloadDisposition,
    pub scene_checksum: u64,
    pub encoded_model: String,
    pub devtools_jsonl: Vec<String>,
}

fn enable_runtime_devtools_flag(runtime: &mut oxide_core::Runtime) -> Result<(), String> {
    let flag_oxc = crate::engine::api::image::compile_script_image(
        b"globalThis.__pui_devtools_enabled = true;",
        "__pui_devtools_enable.js",
    )
    .map_err(|e| format!("failed to compile devtools flag script: {e}"))?;
    let _ = runtime
        .run_image(&flag_oxc)
        .map_err(|e| format!("failed to set devtools flag: {e}"))?;
    Ok(())
}

/// Execute one state-preserving `qjsc ui dev` cycle (`encode` -> `schema` -> `decode` / `migrate` / `init`),
/// emitting the 3 DevTools JSON-lines channels (`model`, `messages`, `frame_cost` with `E9` instructions).
pub fn dev_reload_cycle_detailed(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    previous_schema: Option<&str>,
    previous_encoded_model: Option<&str>,
    ticks: usize,
    collect_devtools: bool,
) -> Result<DevReloadOutcome, String> {
    let viewport = (ui_host::DEFAULT_VIEWPORT_W, ui_host::DEFAULT_VIEWPORT_H);
    let tick_hz = ui_host::DEFAULT_TICK_HZ;
    let mut rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default())
        .map_err(|e| format!("failed to create core runtime: {e:?}"))?;
    if collect_devtools {
        enable_runtime_devtools_flag(&mut rt)?;
    }
    let host = ui_host::TreeUiHost::with_viewport(viewport.0, viewport.1);
    let mut drv = ui_host::LinearAppDriver::with_config(host, viewport, tick_hz);
    drv.set_dev_atomic_mode(true);
    drv.install(&mut rt)
        .map_err(|e| format!("failed to install globalThis.ui: {e}"))?;
    if let Some(dcst) = styles_bin {
        drv.backend_mut()
            .load_styles(dcst)
            .map_err(|e| format!("failed to load DCST styles: {e}"))?;
    }
    match rt.run_image(oxc_bytes) {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => {
            return Err(
                "application image threw an uncaught exception during evaluation".to_owned(),
            );
        }
        Err(e) => return Err(format!("failed to decode OXBC image: {e}")),
    }
    rt.run_jobs()
        .map_err(|_| "promise job failed after evaluating application image".to_owned())?;

    let disposition = match (previous_schema, previous_encoded_model) {
        (Some(prev_s), Some(prev_m)) if !prev_m.is_empty() => drv
            .mount_with_reload(&mut rt, prev_s, prev_m)
            .map_err(|e| format!("mount_with_reload failed: {e}"))?,
        _ => {
            drv.mount(&mut rt)
                .map_err(|e| format!("Protocol v1 mount failed: {e}"))?;
            ui_host::ReloadDisposition::FreshInit
        }
    };

    if collect_devtools {
        rt.set_instruction_counting(true);
        let _ = drv.devtools_snapshot(&mut rt);
    }

    let mut devtools_jsonl = Vec::new();
    for step in 1..=ticks {
        let tick = step as u64;
        let input = if step == 1 {
            ui_host::TickInput::buttons(tick, 0x0100) // PocketJS BTN.LTRIGGER ("A" / StopWatch KEYA)
        } else {
            ui_host::TickInput::idle(tick)
        };
        let tel_before = rt.telemetry();
        let insns_before = rt.executed_instructions();
        let host_ops_before = drv.host_op_count();

        let out = drv
            .tick(&mut rt, input)
            .map_err(|e| format!("dev tick {step} failed: {e}"))?;

        if collect_devtools {
            let tel_after = rt.telemetry();
            let insns_after = rt.executed_instructions();
            let host_ops_delta = drv.host_op_count().saturating_sub(host_ops_before);
            let bytes_delta = tel_after.alloc_bytes.saturating_sub(tel_before.alloc_bytes);
            let gc_delta = tel_after
                .gc_collections
                .saturating_sub(tel_before.gc_collections);
            let insns_delta = insns_after.saturating_sub(insns_before);
            let kernel_snap = drv
                .devtools_snapshot(&mut rt)
                .ok()
                .flatten()
                .unwrap_or_else(|| "{\"frameCost\":{\"messages\":0,\"bindingsEvaluated\":0,\"hostOps\":0},\"messages\":[]}".to_owned());

            devtools_jsonl.push(format!(
                "{{\"channel\":\"messages\",\"frame\":{step},\"tick\":{tick},\"snapshot\":{kernel_snap}}}"
            ));
            devtools_jsonl.push(format!(
                "{{\"channel\":\"frame_cost\",\"frame\":{step},\"tick\":{tick},\"skippedIdle\":{},\"hostOps\":{host_ops_delta},\"bytesAllocated\":{bytes_delta},\"collections\":{gc_delta},\"instructions\":{insns_delta},\"kernel\":{kernel_snap}}}",
                if out.skipped_idle { "true" } else { "false" }
            ));
        }
    }

    let scene_checksum = drv.scene_checksum();
    let schema = drv.schema().to_owned();
    let encoded_model = drv
        .encode_model(&mut rt)
        .map_err(|e| format!("dev encode_model failed: {e}"))?;
    drv.teardown(&mut rt);

    if collect_devtools {
        let disp_str = match disposition {
            ui_host::ReloadDisposition::FreshInit => "fresh_init",
            ui_host::ReloadDisposition::DecodedSameSchema => "decoded_same_schema",
            ui_host::ReloadDisposition::MigratedFromOldSchema => "migrated",
            ui_host::ReloadDisposition::FallbackInitNoMigrate => "fallback_init_no_migrate",
        };
        let mut model_line = String::from("{\"channel\":\"model\",\"schema\":\"");
        push_json_escaped(&mut model_line, &schema);
        model_line.push_str("\",\"disposition\":\"");
        model_line.push_str(disp_str);
        model_line.push_str("\",\"structure\":");
        if encoded_model.starts_with('{') || encoded_model.starts_with('[') {
            model_line.push_str(&encoded_model);
        } else {
            model_line.push('"');
            push_json_escaped(&mut model_line, &encoded_model);
            model_line.push('"');
        }
        model_line.push_str(",\"encoded\":\"");
        push_json_escaped(&mut model_line, &encoded_model);
        model_line.push_str("\"}");
        devtools_jsonl.push(model_line);
    }

    Ok(DevReloadOutcome {
        schema,
        disposition,
        scene_checksum,
        encoded_model,
        devtools_jsonl,
    })
}

/// Execute one hot-reload state-preservation step (`qjsc ui dev`): boots `oxc_bytes`
/// restoring `previous_encoded_model` when `previous_schema` matches (or migrating via
/// `app.migrate`), advances `ticks`, and returns `(schema, scene_checksum, next_encoded_model, restored_previous)`.
pub fn dev_reload_cycle(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    _new_schema: &str,
    previous_schema: Option<&str>,
    previous_encoded_model: Option<&str>,
    ticks: usize,
) -> Result<(String, u64, String, bool), String> {
    let out = dev_reload_cycle_detailed(
        oxc_bytes,
        styles_bin,
        previous_schema,
        previous_encoded_model,
        ticks,
        false,
    )?;
    let restored = matches!(
        out.disposition,
        ui_host::ReloadDisposition::DecodedSameSchema
            | ui_host::ReloadDisposition::MigratedFromOldSchema
    );
    Ok((out.schema, out.scene_checksum, out.encoded_model, restored))
}

/// Replace a running application underneath its live state (`Design D22`, `Implementation §13`):
/// 1. Captures the encoded model text and numeric workspaces (`buffer(...)`) from `(old_runtime, old_driver)`.
/// 2. Tears down and drops the old runtime (discarding local transients, pending timers, and async work).
/// 3. Creates a fresh runtime, loads `new_oxc_bytes`, compares structure hashes, and restores via
///    `decode`, `migrate`, or `init` fallback (restoring numeric workspaces when state is preserved).
/// 4. Mounts the complete interface and reconciles subscriptions from the model.
pub fn replace_running_app(
    mut old_runtime: oxide_core::Runtime,
    mut old_driver: ui_host::LinearAppDriver<ui_host::TreeUiHost>,
    new_oxc_bytes: &[u8],
    new_styles_bin: Option<&[u8]>,
) -> Result<
    (
        oxide_core::Runtime,
        ui_host::LinearAppDriver<ui_host::TreeUiHost>,
        ui_host::ReloadDisposition,
        ui_host::AppReplacementSnapshot,
    ),
    String,
> {
    let viewport = old_driver.viewport();
    let tick_hz = old_driver.tick_hz();
    let snap = old_driver
        .capture_replacement_snapshot(&mut old_runtime)
        .map_err(|e| format!("capture_replacement_snapshot failed: {e}"))?;
    old_driver.teardown(&mut old_runtime);
    drop(old_driver);
    drop(old_runtime);

    let mut new_rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default())
        .map_err(|e| format!("failed to create replacement runtime: {e:?}"))?;
    let new_host = ui_host::TreeUiHost::with_viewport(viewport.0, viewport.1);
    let mut new_drv = ui_host::LinearAppDriver::with_config(new_host, viewport, tick_hz);
    new_drv
        .install(&mut new_rt)
        .map_err(|e| format!("failed to install globalThis.ui on replacement runtime: {e}"))?;
    if let Some(dcst) = new_styles_bin {
        new_drv
            .backend_mut()
            .load_styles(dcst)
            .map_err(|e| format!("failed to load DCST styles on replacement runtime: {e}"))?;
    }
    match new_rt.run_image(new_oxc_bytes) {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => {
            return Err("replacement application image threw during evaluation".to_owned());
        }
        Err(e) => return Err(format!("failed to decode replacement OXBC image: {e}")),
    }
    new_rt
        .run_jobs()
        .map_err(|_| "promise job failed after evaluating replacement image".to_owned())?;
    let disp = new_drv
        .mount_from_replacement_snapshot(&mut new_rt, &snap)
        .map_err(|e| format!("mount_from_replacement_snapshot failed: {e}"))?;
    Ok((new_rt, new_drv, disp, snap))
}
