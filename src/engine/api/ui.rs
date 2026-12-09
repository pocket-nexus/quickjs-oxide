//! Public Rust entry points of the Perceus-UI v1 compiler (`qjsc ui check`,
//! `qjsc ui build`, `qjsc ui inspect`, Reference Backend, Layer 7 self-replay, and differential generator).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub use crate::engine::compiler::ui::diag::{
    UiDiagnostic, UiFixEdit, UiRelatedSpan, UiRuleClass, UiSeverity, UiSpan, diagnostics_to_json,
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
    CompiledStyles, StyleCompiler, StyleDiagnostic, StyleDiagnosticCode, StyleRecord,
    StyleTableError, StyleTableSummary, ThemeConfig, decode_style_table,
    decode_style_table_summary, encode_style_table, inspect_style_table, pak, pkb,
};
pub use crate::engine::compiler::ui::view::HostEncoding;
pub use oxide_core::ui_host;
use oxide_core::ui_host::UiBackend;

use crate::engine::compiler::ui::diag::push_json_escaped;
use crate::engine::compiler::ui::{
    DEFAULT_DIRTY_BIT_BUDGET, PipelineConfig, inspect_artifacts, run_check_pipeline,
    run_full_pipeline,
};

/// Options controlling Perceus-UI dialect checking (`check_ui_entry`).
#[derive(Clone, Debug)]
pub struct UiCheckOptions {
    /// Optional root directory containing `"perceus-ui"` packages; falls back to embedded prelude when `None`.
    pub packages_root: Option<PathBuf>,
    /// Optional in-memory virtual file map (`path -> source`) overriding filesystem reads.
    pub virtual_files: Option<BTreeMap<PathBuf, String>>,
    /// Enforce rules of speed as errors (`D17`). When `false` (permissive), speed rules are reported
    /// as warnings (`finding_count`) and programs with `>= 1` speed findings run on the Reference Backend.
    pub strict_mode: bool,
    /// Optional whitelist of target host capabilities; any undeclared capability triggers `PUI620`.
    pub allowed_capabilities: Option<BTreeSet<String>>,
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
    /// Compiled `DCST` v2 binary style table (`styles.bin`).
    pub styles_bin: Vec<u8>,
    /// JSON style & image resource manifest (`style-manifest.json`).
    pub style_manifest_json: String,
    /// JSON application manifest (`version`, `schema`, `backend`, `strict`, `capabilities`, `transactions`).
    pub app_manifest_json: String,
    /// Machine-readable and human-readable Build Report (`--report`).
    pub build_report: UiBuildReport,
    /// Non-error diagnostics (speed findings in permissive mode and `PUI810` notes) emitted during build.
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
        dirty_bits_enabled: true,
        use_reference_backend: false,
    };
    run_check_pipeline(entry_path, &cfg)
}

/// Compile a Perceus-UI `.tsx` entry point (`D17`):
/// - in strict mode (or permissive mode with `0` speed findings), compiles via the
///   **Optimized Incremental Backend** into `.oxc` bytecode verified by `PUI801`;
/// - in permissive mode with `>= 1` speed findings, compiles via the **Reference Backend**
///   (`Implementation §2.11`) while reporting all findings in `diagnostics` and `build_report`.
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
        styles_bin: art.styles_bin,
        style_manifest_json: art.style_manifest_json,
        app_manifest_json: art.app_manifest_json,
        build_report: art.build_report,
        diagnostics: diags,
    })
}

/// Compile a Perceus-UI `.tsx` entry point explicitly onto the **True Reference Backend**
/// (`Implementation §2.11`: frozen ordinary JS model, copy-on-write revocable drafts, ordinary
/// JS reconciler) for Layer 3 frame-by-frame scene checksum differential verification.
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

/// Summary of an automated headless Protocol v1 smoke, Layer 3 differential, and Layer 7 self-replay run (`qjsc ui test`).
#[derive(Clone, Debug)]
pub struct HeadlessSmokeOutcome {
    pub schema: String,
    pub mount_checksum: u64,
    pub final_checksum: u64,
    pub frames_run: usize,
    pub idle_frames_skipped: usize,
    pub host_ops: u64,
    pub gc_collections: u64,
    pub tape_text: String,
    pub encoded_model: String,
    pub self_replay_verified: bool,
}

fn boot_oxc_driver(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    viewport: (i32, i32),
    tick_hz: u32,
    dev_atomic: bool,
    encoded_model: Option<&str>,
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
    driver.set_dev_atomic_mode(dev_atomic);
    driver
        .install(&mut runtime)
        .map_err(|e| format!("failed to install globalThis.ui: {e}"))?;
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
    driver.start_recording();
    if let Some(model_str) = encoded_model {
        driver
            .mount_with_encoded_model(&mut runtime, model_str)
            .map_err(|e| format!("mount_with_encoded_model failed: {e}"))?;
    } else {
        driver
            .mount(&mut runtime)
            .map_err(|e| format!("Protocol v1 mount failed: {e}"))?;
    }
    Ok((runtime, driver))
}

/// Run a compiled `.oxc` image on [`ui_host::TreeUiHost`] for `frames` ticks, optionally comparing
/// frame-by-frame against a `reference_oxc` image (Layer 3 semantic differential), and automatically
/// verifying Layer 7 deterministic tape self-replay (`D18`, `Quality & Tooling §2`).
pub fn run_headless_oxc_smoke(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    reference_oxc: Option<&[u8]>,
    frames: usize,
) -> Result<HeadlessSmokeOutcome, String> {
    let viewport = (ui_host::DEFAULT_VIEWPORT_W, ui_host::DEFAULT_VIEWPORT_H);
    let tick_hz = ui_host::DEFAULT_TICK_HZ;
    let (mut rt, mut drv) =
        boot_oxc_driver(oxc_bytes, styles_bin, viewport, tick_hz, true, None)?;
    let mut ref_pair = match reference_oxc {
        Some(ref_bytes) => Some(boot_oxc_driver(
            ref_bytes, styles_bin, viewport, tick_hz, true, None,
        )?),
        None => None,
    };

    let mount_checksum = drv.scene_checksum();
    if let Some((_, ref rdrv)) = ref_pair {
        let ref_ck = rdrv.scene_checksum();
        if mount_checksum != ref_ck {
            return Err(format!(
                "Layer 3 differential mismatch at mount: optimized=0x{mount_checksum:016x} vs reference=0x{ref_ck:016x}\n--- OPTIMIZED ---\n{}--- REFERENCE ---\n{}",
                drv.backend().debug_dump(),
                rdrv.backend().debug_dump()
            ));
        }
    }

    let gc_before = rt.telemetry().gc_collections;
    let mut idle_skipped = 0usize;
    let mut per_frame_models = Vec::with_capacity(frames);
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
        let step_model = drv
            .encode_model(&mut rt)
            .map_err(|e| format!("encode_model at tick {tick} failed: {e}"))?;
        per_frame_models.push((tick, step_model));

        if let Some((ref mut rrt, ref mut rdrv)) = ref_pair {
            rdrv.tick(rrt, input)
                .map_err(|e| format!("reference tick {tick} failed: {e}"))?;
            let opt_ck = drv.scene_checksum();
            let ref_ck = rdrv.scene_checksum();
            if opt_ck != ref_ck {
                let opt_m = &per_frame_models.last().map(|(_, m)| m.as_str()).unwrap_or("");
                let ref_m = rdrv.encode_model(rrt).unwrap_or_default();
                return Err(format!(
                    "Layer 3 differential mismatch at tick {tick}: optimized=0x{opt_ck:016x} vs reference=0x{ref_ck:016x}\nopt_model={opt_m}\nref_model={ref_m}\n--- OPTIMIZED ---\n{}--- REFERENCE ---\n{}",
                    drv.backend().debug_dump(),
                    rdrv.backend().debug_dump()
                ));
            }
        }
    }

    let gc_after = rt.telemetry().gc_collections;
    let final_checksum = drv.scene_checksum();
    let host_ops = drv.host_op_count();
    let schema = drv.schema().to_owned();
    let encoded_model = drv
        .encode_model(&mut rt)
        .map_err(|e| format!("encode_model failed: {e}"))?;
    let tape = drv
        .take_tape()
        .ok_or_else(|| "missing recorded tape".to_owned())?;
    let tape_text = tape.encode();
    drv.teardown(&mut rt);
    if let Some((mut rrt, mut rdrv)) = ref_pair {
        rdrv.teardown(&mut rrt);
    }

    // Automatic Layer 7 Tape Self-Replay (`D18` / `Quality & Tooling §2`):
    // Re-runs the recorded tape in a fresh `Runtime` and verifies both scene checksum AND
    // encoded model equality on every single frame (catching impure `*.plain.ts` helpers!).
    verify_layer7_self_replay(
        oxc_bytes,
        styles_bin,
        &tape_text,
        Some(&per_frame_models),
        &encoded_model,
    )?;

    Ok(HeadlessSmokeOutcome {
        schema,
        mount_checksum,
        final_checksum,
        frames_run: frames,
        idle_frames_skipped: idle_skipped,
        host_ops,
        gc_collections: gc_after.saturating_sub(gc_before),
        tape_text,
        encoded_model,
        self_replay_verified: true,
    })
}

fn perturb_runtime_ambient_entropy(runtime: &mut oxide_core::Runtime) -> Result<(), String> {
    let probe_oxc =
        crate::engine::api::image::compile_script_image(b"Math.random();", "__pui_layer7_probe.js")
            .map_err(|e| format!("failed to compile entropy probe: {e}"))?;
    let _ = runtime
        .run_image(&probe_oxc)
        .map_err(|e| format!("failed to run entropy probe: {e}"))?;
    Ok(())
}

/// Layer 7 deterministic tape self-replay verification (`Quality & Tooling §2`, `D18`):
/// replays `tape_text` in a clean VM (with perturbed ambient PRNG state so hidden `Math.random()`
/// calls inside ordinary `*.plain.ts` helpers cannot hide behind identical startup seeds) and checks
/// every frame's scene checksum (plus per-frame encoded model snapshots when provided, and final model).
pub fn verify_layer7_self_replay(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    tape_text: &str,
    expected_frame_models: Option<&[(u64, String)]>,
    expected_final_model: &str,
) -> Result<(), String> {
    let tape = ui_host::Tape::decode(tape_text).map_err(|e| format!("invalid tape: {e}"))?;
    let mut rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default())
        .map_err(|e| format!("failed to create core runtime: {e:?}"))?;
    perturb_runtime_ambient_entropy(&mut rt)?;
    let host = ui_host::TreeUiHost::with_viewport(tape.viewport.0, tape.viewport.1);
    let mut drv = ui_host::LinearAppDriver::with_config(host, tape.viewport, tape.tick_hz);
    drv.set_dev_atomic_mode(false);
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
            return Err("application image threw during Layer 7 evaluation".to_owned());
        }
        Err(e) => return Err(format!("failed to decode OXBC image: {e}")),
    }
    rt.run_jobs()
        .map_err(|_| "promise job failed after evaluating application image".to_owned())?;
    drv.mount(&mut rt)
        .map_err(|e| format!("Protocol v1 mount failed: {e}"))?;
    drv.stop_recording();

    if let Some(expected_mount) = tape.initial_checksum {
        let got_mount = drv.scene_checksum();
        if got_mount != expected_mount {
            drv.teardown(&mut rt);
            return Err(format!(
                "Layer 7 self-replay mount checksum mismatch (impure `init()` or ordinary module state): expected 0x{expected_mount:016x}, got 0x{got_mount:016x}"
            ));
        }
    }

    for (idx, frame) in tape.frames.iter().enumerate() {
        for d in &frame.deliveries {
            drv.queue_delivery(d.request_id, d.ok, d.value.clone());
        }
        let input = ui_host::TickInput {
            tick: frame.tick,
            buttons: frame.buttons,
            touches: frame.touches.clone(),
            hits: frame.hits.clone(),
        };
        drv.tick(&mut rt, input).map_err(|e| {
            format!(
                "Layer 7 self-replay frame #{idx} (tick {}) failed: {e}",
                frame.tick
            )
        })?;
        let got_ck = drv.scene_checksum();
        if got_ck != frame.expected_checksum {
            drv.teardown(&mut rt);
            return Err(format!(
                "Layer 7 self-replay scene checksum mismatch at frame #{idx} (tick {}): expected 0x{:016x}, got 0x{got_ck:016x} (check ordinary `*.plain.ts` helpers for hidden state or non-determinism)",
                frame.tick, frame.expected_checksum
            ));
        }
        if let Some(models) = expected_frame_models
            && let Some((_, exp_m)) = models.get(idx)
        {
            let got_m = drv
                .encode_model(&mut rt)
                .map_err(|e| format!("Layer 7 self-replay encode_model failed: {e}"))?;
            if got_m != *exp_m {
                drv.teardown(&mut rt);
                return Err(format!(
                    "Layer 7 self-replay model divergence at frame #{idx} (tick {}): expected `{exp_m}`, got `{got_m}`",
                    frame.tick
                ));
            }
        }
    }

    let final_m = drv
        .encode_model(&mut rt)
        .map_err(|e| format!("Layer 7 self-replay final encode_model failed: {e}"))?;
    drv.teardown(&mut rt);
    if final_m != expected_final_model {
        return Err(format!(
            "Layer 7 self-replay final model mismatch: expected `{expected_final_model}`, got `{final_m}`"
        ));
    }
    Ok(())
}

/// Replay a serialized `PUI_TAPE v1` tape against `oxc_bytes` up to `max_frames`
/// (`None` replays all frames), returning `(frame_checksums, encoded_model)`.
pub fn replay_headless_oxc_tape(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    tape_text: &str,
    max_frames: Option<usize>,
) -> Result<(Vec<(u64, u64)>, String), String> {
    let tape = ui_host::Tape::decode(tape_text).map_err(|e| format!("invalid tape: {e}"))?;
    let (mut rt, mut drv) = boot_oxc_driver(
        oxc_bytes,
        styles_bin,
        tape.viewport,
        tape.tick_hz,
        false,
        None,
    )?;
    drv.stop_recording();

    if let Some(expected_mount) = tape.initial_checksum {
        let got_mount = drv.scene_checksum();
        if got_mount != expected_mount {
            return Err(format!(
                "mount checksum mismatch: expected 0x{expected_mount:016x}, got 0x{got_mount:016x}"
            ));
        }
    }

    let limit = max_frames.unwrap_or(tape.frames.len()).min(tape.frames.len());
    let mut frame_checksums = Vec::with_capacity(limit);
    for (idx, frame) in tape.frames.iter().take(limit).enumerate() {
        for d in &frame.deliveries {
            drv.queue_delivery(d.request_id, d.ok, d.value.clone());
        }
        let input = ui_host::TickInput {
            tick: frame.tick,
            buttons: frame.buttons,
            touches: frame.touches.clone(),
            hits: frame.hits.clone(),
        };
        drv.tick(&mut rt, input)
            .map_err(|e| format!("replay frame #{idx} (tick {}) failed: {e}", frame.tick))?;
        let got = drv.scene_checksum();
        if got != frame.expected_checksum {
            return Err(format!(
                "replay checksum mismatch at frame #{idx} (tick {}): expected 0x{:016x}, got 0x{got:016x}",
                frame.tick, frame.expected_checksum
            ));
        }
        frame_checksums.push((frame.tick, got));
    }

    let encoded = drv
        .encode_model(&mut rt)
        .map_err(|e| format!("encode_model after replay failed: {e}"))?;
    drv.teardown(&mut rt);
    Ok((frame_checksums, encoded))
}

/// Detailed result of one `qjsc ui dev` reload & execution cycle (`Quality & Tooling §3–§4`).
#[derive(Clone, Debug)]
pub struct DevReloadOutcome {
    pub schema: String,
    pub disposition: ui_host::ReloadDisposition,
    pub scene_checksum: u64,
    pub checkpoint_encoded_model: String,
    pub encoded_model: String,
    pub tape_text: String,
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
/// recording a checkpoint + input tape for stateless time-travel and emitting the 4 DevTools JSON-lines
/// channels (`model`, `messages`, `frame_cost` with `E9` instructions, and `time_travel`).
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
    drv.start_recording();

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

    let checkpoint_encoded_model = drv
        .encode_model(&mut rt)
        .map_err(|e| format!("dev checkpoint encode_model failed: {e}"))?;
    if collect_devtools {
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
    let tape_text = drv
        .take_tape()
        .map(|t| t.encode())
        .unwrap_or_default();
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

        let mut tt_line = format!(
            "{{\"channel\":\"time_travel\",\"frames\":{ticks},\"finalChecksum\":\"0x{scene_checksum:016x}\",\"checkpoint\":\""
        );
        push_json_escaped(&mut tt_line, &checkpoint_encoded_model);
        tt_line.push_str("\"}");
        devtools_jsonl.push(tt_line);
    }

    Ok(DevReloadOutcome {
        schema,
        disposition,
        scene_checksum,
        checkpoint_encoded_model,
        encoded_model,
        tape_text,
        devtools_jsonl,
    })
}

/// Stateless DevTools Time Travel (`Quality & Tooling §4`): replays from `checkpoint_encoded_model`
/// plus `tape_text` to `target_frame` without retaining any historical model references,
/// returning `(replayed_frames, scene_checksum, encoded_model_at_frame)`.
pub fn time_travel_from_checkpoint(
    oxc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    checkpoint_encoded_model: &str,
    tape_text: &str,
    target_frame: usize,
) -> Result<(usize, u64, String), String> {
    let tape = ui_host::Tape::decode(tape_text).map_err(|e| format!("invalid tape: {e}"))?;
    let (mut rt, mut drv) = boot_oxc_driver(
        oxc_bytes,
        styles_bin,
        tape.viewport,
        tape.tick_hz,
        false,
        Some(checkpoint_encoded_model),
    )?;
    drv.stop_recording();
    let limit = target_frame.min(tape.frames.len());
    for (idx, frame) in tape.frames.iter().take(limit).enumerate() {
        for d in &frame.deliveries {
            drv.queue_delivery(d.request_id, d.ok, d.value.clone());
        }
        let input = ui_host::TickInput {
            tick: frame.tick,
            buttons: frame.buttons,
            touches: frame.touches.clone(),
            hits: frame.hits.clone(),
        };
        drv.tick(&mut rt, input).map_err(|e| {
            format!(
                "time-travel frame #{idx} (tick {}) failed: {e}",
                frame.tick
            )
        })?;
    }
    let checksum = drv.scene_checksum();
    let encoded = drv
        .encode_model(&mut rt)
        .map_err(|e| format!("time-travel encode_model failed: {e}"))?;
    drv.teardown(&mut rt);
    Ok((limit, checksum, encoded))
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
