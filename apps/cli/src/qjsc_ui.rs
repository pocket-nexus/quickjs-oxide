//! `qjsc ui` subcommands for Perceus-UI v1 (`check`, `build`, `test`, `replay`,
//! `inspect`, `pack`, `new`, `dev`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use quickjs_oxide::engine::api::ui::{
    HostEncoding, UiBuildOptions, UiCheckOptions, UiDiagnostic, UiRuleClass, UiSeverity,
    build_ui_entry, build_ui_reference_entry, check_ui_entry, dev_reload_cycle_detailed,
    diagnostics_to_json, inspect_style_table, inspect_ui_products, pak, pkb,
    replay_headless_oxc_tape, run_headless_oxc_smoke, time_travel_from_checkpoint, ui_host,
};

pub const UI_USAGE: &str = "\
usage: qjsc ui <subcommand> [options]

subcommands:
  check [--json] [--strict|--no-strict] <entry.tsx>
      parse, link, and run all static dialect, style, and Perceus ownership checks (permissive by default)
  build <entry.tsx> -o <dir> [--strict|--no-strict] [--backend direct|cmdbuf] [--no-perceus] [--no-dirty-bits] [--reference] [--print-ir] [--emit-ts]
      compile an application into app.oxc, styles.bin (DCST), manifest.json, and build-report (strict by default)
  test [entry.tsx|dir] [--strict|--no-strict] [--frames N] [--save-tape DIR]
      run headless Protocol v1 smoke, Layer 3 differential, and automatic Layer 7 tape self-replay (permissive by default)
  replay <tape> --app <entry.tsx|build-dir|app.oxc> [--frame N] [--export-model OUT]
      deterministically replay an input tape frame by frame and verify scene checksums
  inspect <build-dir|app.oxc|styles.bin|app.pkb> [--json]
      summarize bytecode image, DCST style table, capabilities, and .pkb sections
  pack <build-dir> [-o <out.pkb>] [--dev] [--pak <assets.pak>] [--base-pkb <base.pkb>]
      pack compiled code and DCST styles into a PocketJS .pkb bundle (strict by default; --dev packs permissive builds)
  new <dir> [--template blank|stopwatch]
      scaffold a Perceus-UI v1 project from a built-in template
  dev <entry.tsx> [--strict|--no-strict] [--once] [--poll-ms N] [--frames N] [--devtools] [--devtools-jsonl FILE|-] [--time-travel FRAME] [--push TARGET]
      watch source files, rebuild incrementally, push to simulator/device, and hot-reload preserving/migrating Model";

pub fn run_ui_subcommand(args: &[String]) -> Result<ExitCode, String> {
    let Some((sub, rest)) = args.split_first() else {
        println!("{UI_USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            println!("{UI_USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        "check" => cmd_check(rest),
        "build" => cmd_build(rest),
        "test" => cmd_test(rest),
        "replay" => cmd_replay(rest),
        "inspect" => cmd_inspect(rest),
        "pack" => cmd_pack(rest),
        "new" => cmd_new(rest),
        "dev" => cmd_dev(rest),
        other => Err(format!(
            "unknown `qjsc ui` subcommand: {other}\n\n{UI_USAGE}"
        )),
    }
}

fn auto_packages_root(entry: &Path) -> Option<PathBuf> {
    let abs = entry.canonicalize().unwrap_or_else(|_| entry.to_path_buf());
    let mut cur = abs.parent();
    while let Some(dir) = cur {
        let candidate = dir.join("packages");
        if candidate.join("perceus-ui").is_dir() {
            return Some(candidate);
        }
        cur = dir.parent();
    }
    let cwd_pkg = Path::new("packages");
    if cwd_pkg.join("perceus-ui").is_dir() {
        return Some(cwd_pkg.to_path_buf());
    }
    None
}

fn format_human_diagnostics(diags: &[UiDiagnostic]) -> String {
    let mut out = String::new();
    for d in diags {
        out.push_str(&d.to_string());
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn has_errors(diags: &[UiDiagnostic]) -> bool {
    diags.iter().any(|d| d.severity == UiSeverity::Error)
}

fn count_speed_findings(diags: &[UiDiagnostic]) -> usize {
    diags
        .iter()
        .filter(|d| d.rule_class == UiRuleClass::Speed)
        .count()
}

fn cmd_check(args: &[String]) -> Result<ExitCode, String> {
    // `D17` / `Quality & Tooling §1`: `check` is permissive by default; `--strict` makes speed findings errors.
    let mut json = false;
    let mut strict = false;
    let mut packages_root: Option<PathBuf> = None;
    let mut entry: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--strict" => strict = true,
            "--no-strict" => strict = false,
            "--packages-root" => {
                i += 1;
                let p = args.get(i).ok_or("--packages-root requires a directory")?;
                packages_root = Some(PathBuf::from(p));
            }
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui check: unknown option: {other}"));
            }
            path => {
                if entry.is_some() {
                    return Err("ui check: expected exactly one <entry.tsx>".into());
                }
                entry = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }
    let entry = entry.ok_or("ui check: missing <entry.tsx>")?;
    let opts = UiCheckOptions {
        packages_root: packages_root.or_else(|| auto_packages_root(&entry)),
        strict_mode: strict,
        ..UiCheckOptions::default()
    };
    let diags = check_ui_entry(&entry, &opts);
    let failed = has_errors(&diags);
    if json {
        println!("{}", diagnostics_to_json(&diags));
    } else if diags.is_empty() {
        println!(
            "qjsc ui check: {} OK (mode={}, 0 diagnostics)",
            entry.display(),
            if strict { "strict" } else { "permissive" }
        );
    } else {
        eprint!("{}", format_human_diagnostics(&diags));
        if !failed {
            println!(
                "qjsc ui check: {} OK (mode=permissive, {} speed finding(s))",
                entry.display(),
                count_speed_findings(&diags)
            );
        }
    }
    Ok(if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn cmd_build(args: &[String]) -> Result<ExitCode, String> {
    // `D17` / `Quality & Tooling §1`: `build` is strict by default; `--no-strict` makes a development build.
    let mut out_dir: Option<PathBuf> = None;
    let mut backend = HostEncoding::Direct;
    let mut reference = false;
    let mut emit_ts = false;
    let mut print_ir = false;
    let mut strict = true;
    let mut perceus_enabled = true;
    let mut dirty_bits_enabled = true;
    let mut dirty_bit_budget: Option<usize> = None;
    let mut packages_root: Option<PathBuf> = None;
    let mut entry: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--output" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or("-o/--output requires an output directory")?;
                out_dir = Some(PathBuf::from(p));
            }
            "--backend" => {
                i += 1;
                let b = args
                    .get(i)
                    .ok_or("--backend requires `direct` or `cmdbuf`")?;
                backend = match b.as_str() {
                    "direct" => HostEncoding::Direct,
                    "cmdbuf" | "command-buffer" | "buffer" => HostEncoding::CommandBuffer,
                    other => return Err(format!("ui build: invalid --backend `{other}`")),
                };
            }
            "--reference" => reference = true,
            "--emit-ts" => emit_ts = true,
            "--print-ir" => print_ir = true,
            "--strict" => strict = true,
            "--no-strict" => strict = false,
            "--no-perceus" => perceus_enabled = false,
            "--no-dirty-bits" => dirty_bits_enabled = false,
            "--dirty-bit-budget" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--dirty-bit-budget requires a positive integer")?;
                dirty_bit_budget = Some(
                    v.parse::<usize>()
                        .map_err(|_| format!("ui build: invalid --dirty-bit-budget `{v}`"))?
                        .max(1),
                );
            }
            "--packages-root" => {
                i += 1;
                let p = args.get(i).ok_or("--packages-root requires a directory")?;
                packages_root = Some(PathBuf::from(p));
            }
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui build: unknown option: {other}"));
            }
            path => {
                if entry.is_some() {
                    return Err("ui build: expected exactly one <entry.tsx>".into());
                }
                entry = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }
    let entry = entry.ok_or("ui build: missing <entry.tsx>")?;
    let out_dir = out_dir.unwrap_or_else(|| entry.with_extension("pui-dist"));
    let mut check_opts = UiCheckOptions {
        packages_root: packages_root.or_else(|| auto_packages_root(&entry)),
        strict_mode: strict,
        ..UiCheckOptions::default()
    };
    if let Some(budget) = dirty_bit_budget {
        check_opts.dirty_bit_budget = budget;
    }
    let opts = UiBuildOptions {
        check: check_opts,
        host_encoding: backend,
        verify_perceus_ownership: perceus_enabled,
        perceus_enabled,
        dirty_bits_enabled,
    };

    let result = if reference {
        build_ui_reference_entry(&entry, &opts)
    } else {
        build_ui_entry(&entry, &opts)
    };
    let products = match result {
        Ok(p) => p,
        Err(diags) => {
            eprint!("{}", format_human_diagnostics(&diags));
            return Ok(ExitCode::from(1));
        }
    };

    if !products.diagnostics.is_empty() {
        eprint!("{}", format_human_diagnostics(&products.diagnostics));
    }

    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
    let oxc_path = out_dir.join("app.oxc");
    let styles_path = out_dir.join("styles.bin");
    let style_manifest_path = out_dir.join("style-manifest.json");
    let app_manifest_path = out_dir.join("manifest.json");
    let report_json_path = out_dir.join("build-report.json");
    let report_txt_path = out_dir.join("build-report.txt");

    std::fs::write(&oxc_path, &products.oxc_bytes)
        .map_err(|e| format!("{}: {e}", oxc_path.display()))?;
    std::fs::write(&styles_path, &products.styles_bin)
        .map_err(|e| format!("{}: {e}", styles_path.display()))?;
    std::fs::write(&style_manifest_path, &products.style_manifest_json)
        .map_err(|e| format!("{}: {e}", style_manifest_path.display()))?;
    std::fs::write(&app_manifest_path, &products.app_manifest_json)
        .map_err(|e| format!("{}: {e}", app_manifest_path.display()))?;
    std::fs::write(&report_json_path, products.build_report.to_json())
        .map_err(|e| format!("{}: {e}", report_json_path.display()))?;
    std::fs::write(&report_txt_path, products.build_report.to_human_string())
        .map_err(|e| format!("{}: {e}", report_txt_path.display()))?;
    if emit_ts || print_ir {
        let ts_path = out_dir.join("generated.debug.ts");
        std::fs::write(&ts_path, &products.generated_ts_debug)
            .map_err(|e| format!("{}: {e}", ts_path.display()))?;
    }
    if print_ir {
        println!("{}", products.generated_ts_debug);
    }

    println!(
        "qjsc ui build: {} -> {} (mode={}, backend={}, findings={}, schema={}, app.oxc={} B, styles.bin={} B, perceus_fns={})",
        entry.display(),
        out_dir.display(),
        if strict { "strict" } else { "permissive" },
        products.build_report.backend,
        products.build_report.finding_count,
        products.build_report.schema_hash,
        products.oxc_bytes.len(),
        products.styles_bin.len(),
        products.build_report.perceus_qualified_functions,
    );
    Ok(ExitCode::SUCCESS)
}

fn discover_app_entries(target: &Path) -> Result<Vec<PathBuf>, String> {
    if target.is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    if !target.is_dir() {
        return Err(format!("path does not exist: {}", target.display()));
    }
    if target.join("app.tsx").is_file() {
        return Ok(vec![target.join("app.tsx")]);
    }
    let mut entries = Vec::new();
    let read_dir = std::fs::read_dir(target).map_err(|e| format!("{}: {e}", target.display()))?;
    for item in read_dir {
        let item = item.map_err(|e| e.to_string())?;
        let p = item.path();
        if p.is_file()
            && p.extension().and_then(|s| s.to_str()) == Some("tsx")
            && !p
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".test.tsx"))
        {
            if let Ok(src) = std::fs::read_to_string(&p)
                && src.contains("defineApp")
            {
                entries.push(p);
            }
        } else if p.is_dir() && p.join("app.tsx").is_file() {
            entries.push(p.join("app.tsx"));
        }
    }
    entries.sort();
    Ok(entries)
}

fn cmd_test(args: &[String]) -> Result<ExitCode, String> {
    // `D17` / `Quality & Tooling §1`: `test` is permissive by default; `--strict` builds as a release does.
    let mut frames: usize = 30;
    let mut strict = false;
    let mut save_tape_dir: Option<PathBuf> = None;
    let mut target: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--strict" => strict = true,
            "--no-strict" => strict = false,
            "--frames" => {
                i += 1;
                let n = args.get(i).ok_or("--frames requires a positive integer")?;
                frames = n
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --frames value: {n}"))?;
            }
            "--save-tape" => {
                i += 1;
                let d = args.get(i).ok_or("--save-tape requires a directory")?;
                save_tape_dir = Some(PathBuf::from(d));
            }
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui test: unknown option: {other}"));
            }
            path => {
                if target.is_some() {
                    return Err("ui test: expected at most one target path".into());
                }
                target = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let target = target.unwrap_or_else(|| PathBuf::from("."));
    if target.is_dir() && target.join("app.oxc").is_file() {
        let oxc =
            std::fs::read(target.join("app.oxc")).map_err(|e| format!("read app.oxc: {e}"))?;
        let styles = std::fs::read(target.join("styles.bin")).ok();
        let outcome = run_headless_oxc_smoke(&oxc, styles.as_deref(), None, frames)?;
        if let Some(dir) = &save_tape_dir {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            std::fs::write(dir.join("app.tape"), &outcome.tape_text).map_err(|e| e.to_string())?;
        }
        println!(
            "PASS {} (mount=0x{:016x}, final=0x{:016x}, frames={}, skipped_idle={}, gc={}, layer7_replay={})",
            target.display(),
            outcome.mount_checksum,
            outcome.final_checksum,
            outcome.frames_run,
            outcome.idle_frames_skipped,
            outcome.gc_collections,
            outcome.self_replay_verified,
        );
        return Ok(ExitCode::SUCCESS);
    }

    let entries = discover_app_entries(&target)?;
    if entries.is_empty() {
        return Err(format!(
            "ui test: no Perceus-UI `defineApp` entry found in {}",
            target.display()
        ));
    }
    if let Some(dir) = &save_tape_dir {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }

    let mut failed = 0usize;
    for entry in &entries {
        let opts = UiBuildOptions {
            check: UiCheckOptions {
                packages_root: auto_packages_root(entry),
                strict_mode: strict,
                ..UiCheckOptions::default()
            },
            verify_perceus_ownership: true,
            ..UiBuildOptions::default()
        };
        let opt_build = match build_ui_entry(entry, &opts) {
            Ok(p) => p,
            Err(diags) => {
                eprintln!("FAIL {} (compile error):", entry.display());
                eprint!("{}", format_human_diagnostics(&diags));
                failed += 1;
                continue;
            }
        };

        let ref_oxc_opt = if opt_build.build_report.backend == "optimized" {
            match build_ui_reference_entry(entry, &opts) {
                Ok(p) => Some(p.oxc_bytes),
                Err(diags) => {
                    eprintln!(
                        "FAIL {} (reference backend compile error):",
                        entry.display()
                    );
                    eprint!("{}", format_human_diagnostics(&diags));
                    failed += 1;
                    continue;
                }
            }
        } else {
            None
        };

        let stem = entry.file_stem().and_then(|s| s.to_str()).unwrap_or("app");

        match run_headless_oxc_smoke(
            &opt_build.oxc_bytes,
            Some(&opt_build.styles_bin),
            ref_oxc_opt.as_deref(),
            frames,
        ) {
            Ok(outcome) => {
                if let Some(dir) = &save_tape_dir {
                    let _ = std::fs::write(dir.join(format!("{stem}.tape")), &outcome.tape_text);
                }
                println!(
                    "PASS {} (backend={}, findings={}, layer7_replay={}, final=0x{:016x}, frames={}, skipped_idle={}, gc={})",
                    entry.display(),
                    opt_build.build_report.backend,
                    opt_build.build_report.finding_count,
                    outcome.self_replay_verified,
                    outcome.final_checksum,
                    outcome.frames_run,
                    outcome.idle_frames_skipped,
                    outcome.gc_collections,
                );
            }
            Err(err) => {
                // Record a failure reproduction tape (`Quality & Tooling §1`: "results; a tape on failure")
                let fail_tape_dir = save_tape_dir.clone().unwrap_or_else(std::env::temp_dir);
                let _ = std::fs::create_dir_all(&fail_tape_dir);
                let fail_tape_path = fail_tape_dir.join(format!("{stem}.fail.tape"));
                if let Ok(fallback) = run_headless_oxc_smoke(
                    &opt_build.oxc_bytes,
                    Some(&opt_build.styles_bin),
                    None,
                    frames.min(5),
                ) {
                    let _ = std::fs::write(&fail_tape_path, &fallback.tape_text);
                } else {
                    let _ = std::fs::write(
                        &fail_tape_path,
                        format!(
                            "PUI_TAPE v1\n# failure reproduction for {}: {err}\n",
                            entry.display()
                        ),
                    );
                }
                eprintln!(
                    "FAIL {}: {err} (failure tape: {})",
                    entry.display(),
                    fail_tape_path.display()
                );
                failed += 1;
            }
        }
    }

    if failed > 0 {
        eprintln!(
            "qjsc ui test: {failed} of {} application(s) failed",
            entries.len()
        );
        Ok(ExitCode::from(1))
    } else {
        println!(
            "qjsc ui test: all {} application(s) passed (mode={})",
            entries.len(),
            if strict { "strict" } else { "permissive" }
        );
        Ok(ExitCode::SUCCESS)
    }
}

fn load_or_build_oxc_and_styles(app_path: &Path) -> Result<(Vec<u8>, Option<Vec<u8>>), String> {
    if app_path.is_dir() {
        let oxc_file = app_path.join("app.oxc");
        if oxc_file.is_file() {
            let oxc =
                std::fs::read(&oxc_file).map_err(|e| format!("{}: {e}", oxc_file.display()))?;
            let styles = std::fs::read(app_path.join("styles.bin")).ok();
            return Ok((oxc, styles));
        }
        if app_path.join("app.tsx").is_file() {
            return load_or_build_oxc_and_styles(&app_path.join("app.tsx"));
        }
    }
    if app_path.extension().and_then(|s| s.to_str()) == Some("oxc") {
        let oxc = std::fs::read(app_path).map_err(|e| format!("{}: {e}", app_path.display()))?;
        let styles = app_path
            .parent()
            .and_then(|p| std::fs::read(p.join("styles.bin")).ok());
        return Ok((oxc, styles));
    }
    let opts = UiBuildOptions {
        check: UiCheckOptions {
            packages_root: auto_packages_root(app_path),
            strict_mode: false,
            ..UiCheckOptions::default()
        },
        ..UiBuildOptions::default()
    };
    let built =
        build_ui_entry(app_path, &opts).map_err(|diags| format_human_diagnostics(&diags))?;
    Ok((built.oxc_bytes, Some(built.styles_bin)))
}

fn cmd_replay(args: &[String]) -> Result<ExitCode, String> {
    let mut tape_path: Option<PathBuf> = None;
    let mut app_path: Option<PathBuf> = None;
    let mut stop_frame: Option<usize> = None;
    let mut export_model: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--app" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or("--app requires <entry.tsx|build-dir|app.oxc>")?;
                app_path = Some(PathBuf::from(p));
            }
            "--frame" | "--until" => {
                i += 1;
                let n = args.get(i).ok_or("--frame requires a frame count")?;
                stop_frame = Some(
                    n.parse::<usize>()
                        .map_err(|_| format!("invalid --frame value: {n}"))?,
                );
            }
            "--export-model" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or("--export-model requires an output file")?;
                export_model = Some(PathBuf::from(p));
            }
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui replay: unknown option: {other}"));
            }
            path => {
                if tape_path.is_some() {
                    return Err("ui replay: expected one <tape> path".into());
                }
                tape_path = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let tape_path = tape_path.ok_or("ui replay: missing <tape> path")?;
    let app_path = app_path.ok_or("ui replay: --app <entry.tsx|build-dir|app.oxc> is required")?;
    let tape_text =
        std::fs::read_to_string(&tape_path).map_err(|e| format!("{}: {e}", tape_path.display()))?;
    let (oxc, styles) = load_or_build_oxc_and_styles(&app_path)?;
    let (checksums, encoded_model) =
        replay_headless_oxc_tape(&oxc, styles.as_deref(), &tape_text, stop_frame)?;

    for (idx, (tick, ck)) in checksums.iter().enumerate() {
        println!("frame #{idx}: tick={tick} checksum=0x{ck:016x}");
    }
    if stop_frame.is_some() {
        println!("model: {encoded_model}");
    }
    if let Some(out) = export_model {
        std::fs::write(&out, &encoded_model).map_err(|e| format!("{}: {e}", out.display()))?;
    }
    println!(
        "qjsc ui replay: verified {} frame(s) identically",
        checksums.len()
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_inspect(args: &[String]) -> Result<ExitCode, String> {
    let mut json = false;
    let mut target: Option<PathBuf> = None;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui inspect: unknown option: {other}"));
            }
            path => {
                if target.is_some() {
                    return Err("ui inspect: expected one target path".into());
                }
                target = Some(PathBuf::from(path));
            }
        }
    }
    let target = target.ok_or("ui inspect: missing <build-dir|app.oxc|styles.bin|app.pkb>")?;

    if target.is_dir() {
        let oxc = std::fs::read(target.join("app.oxc"))
            .map_err(|e| format!("{}: {e}", target.join("app.oxc").display()))?;
        let styles = std::fs::read(target.join("styles.bin"))
            .map_err(|e| format!("{}: {e}", target.join("styles.bin").display()))?;
        let manifest = std::fs::read_to_string(target.join("manifest.json")).ok();
        let report = inspect_ui_products(&oxc, &styles, manifest.as_deref())?;
        if json {
            println!("{}", report.to_json());
        } else {
            print!("{}", report.to_human_string());
            if let Ok(full_txt) = std::fs::read_to_string(target.join("build-report.txt")) {
                println!("\n{full_txt}");
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    let bytes = std::fs::read(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    if bytes.starts_with(b"DCST") {
        let summary = inspect_style_table(&bytes).map_err(|e| e.to_string())?;
        println!(
            "DCST v{}: {} styles, {} animations, {} total properties ({} B)",
            summary.version,
            summary.record_count,
            summary.animation_count,
            summary.total_prop_count,
            bytes.len()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if bytes.len() >= 4
        && u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == pkb::BUNDLE_MAGIC
    {
        let bundle = pkb::unpack_pkb(&bytes).map_err(|e| e.to_string())?;
        println!(
            "PKBD v1 bundle ({} B, host_abi={}, {} sections):",
            bytes.len(),
            bundle.host_abi,
            bundle.sections.len()
        );
        for sec in &bundle.sections {
            println!(
                "  section {} ({}): {} B",
                sec.kind,
                pkb::section_name(sec.kind),
                sec.bytes.len()
            );
            if sec.kind == pkb::section::BYTECODE
                && let Ok(env) = pkb::decode_qjbc_envelope(&sec.bytes)
            {
                let abi_hex: String = env.engine_abi.iter().map(|b| format!("{b:02x}")).collect();
                println!(
                    "    QJBC v{}: engine_abi={}, oxbc_payload={} B",
                    pkb::QJBC_VERSION,
                    abi_hex,
                    env.bytecode.len()
                );
            } else if sec.kind == pkb::section::PAK
                && let Ok(blobs) = pak::unpack_pak(&sec.bytes)
            {
                println!("    PAK entries: {}", blobs.len());
                for blob in &blobs {
                    if blob.key == pak::KEY_STYLES
                        && let Ok(st) = inspect_style_table(&blob.data)
                    {
                        println!(
                            "      ui:styles -> DCST v{} ({} styles, {} anims, {} B)",
                            st.version,
                            st.record_count,
                            st.animation_count,
                            blob.data.len()
                        );
                    }
                }
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Standalone .oxc image
    let empty_dcst =
        quickjs_oxide::engine::api::ui::encode_style_table(&[], &[]).map_err(|e| e.to_string())?;
    let report = inspect_ui_products(&bytes, &empty_dcst, None)?;
    if json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.to_human_string());
    }
    Ok(ExitCode::SUCCESS)
}

fn manifest_is_permissive(build_dir: &Path) -> bool {
    for fname in ["manifest.json", "build-report.json"] {
        if let Ok(txt) = std::fs::read_to_string(build_dir.join(fname)) {
            let compact: String = txt.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.contains("\"strict\":false") || compact.contains("\"backend\":\"reference\"")
            {
                return true;
            }
        }
    }
    false
}

fn assemble_pkb_bundle_bytes(
    oxc_bytes: &[u8],
    styles_bin: &[u8],
    pak_path: Option<&Path>,
    base_pkb_path: Option<&Path>,
    dev_bundle: bool,
) -> Result<Vec<u8>, String> {
    if let Some(base_path) = base_pkb_path {
        let raw_pkb =
            std::fs::read(base_path).map_err(|e| format!("{}: {e}", base_path.display()))?;
        return pkb::repack_pkb_for_oxide(&raw_pkb, oxc_bytes, Some(styles_bin), None, false)
            .map_err(|e| e.to_string());
    }
    let pak_bytes = if let Some(in_pak) = pak_path {
        let raw_pak = std::fs::read(in_pak).map_err(|e| format!("{}: {e}", in_pak.display()))?;
        pak::patch_pak_with_dcst(&raw_pak, styles_bin).map_err(|e| e.to_string())?
    } else {
        let blobs = vec![pak::PakBlob {
            key: pak::KEY_STYLES.to_owned(),
            dtype: pak::dtype::U8,
            data: styles_bin.to_vec(),
        }];
        pak::pack_pak(&blobs).map_err(|e| e.to_string())?
    };
    let identity = pkb::encode_identity(&pkb::PkbIdentity {
        output: if dev_bundle {
            "app.dev.pkb".to_owned()
        } else {
            "app.pkb".to_owned()
        },
        id: if dev_bundle {
            "nexus.pocket.perceus-ui-dev".to_owned()
        } else {
            "nexus.pocket.perceus-ui-app".to_owned()
        },
        title: if dev_bundle {
            "Perceus-UI Development Application".to_owned()
        } else {
            "Perceus-UI Application".to_owned()
        },
    })
    .map_err(|e| e.to_string())?;
    let engine_abi = pkb::default_oxide_engine_abi();
    let qjbc = pkb::encode_qjbc_envelope(&engine_abi, oxc_bytes).map_err(|e| e.to_string())?;
    let bundle = pkb::PkbBundle {
        host_abi: 1,
        profile_hash: [0u8; 32],
        sections: vec![
            pkb::PkbSection {
                kind: pkb::section::IDENTITY,
                bytes: identity,
            },
            pkb::PkbSection {
                kind: pkb::section::PAK,
                bytes: pak_bytes,
            },
            pkb::PkbSection {
                kind: pkb::section::BYTECODE,
                bytes: qjbc,
            },
        ],
    };
    pkb::pack_pkb(&bundle).map_err(|e| e.to_string())
}

fn cmd_pack(args: &[String]) -> Result<ExitCode, String> {
    // `D17` / `Quality & Tooling §1`: `pack` takes a strict build by default; a permissive build
    // is packed ONLY when `--dev` (`--no-strict`) is explicitly supplied.
    let mut build_dir: Option<PathBuf> = None;
    let mut pak_path: Option<PathBuf> = None;
    let mut base_pkb_path: Option<PathBuf> = None;
    let mut out_pkb: Option<PathBuf> = None;
    let mut allow_dev = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dev" | "--no-strict" => allow_dev = true,
            "--strict" => allow_dev = false,
            "--pak" => {
                i += 1;
                let p = args.get(i).ok_or("--pak requires an input .pak file")?;
                pak_path = Some(PathBuf::from(p));
            }
            "--base-pkb" => {
                i += 1;
                let p = args.get(i).ok_or("--base-pkb requires a base .pkb file")?;
                base_pkb_path = Some(PathBuf::from(p));
            }
            "-o" | "--output" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or("-o/--output requires an output .pkb path")?;
                out_pkb = Some(PathBuf::from(p));
            }
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui pack: unknown option: {other}"));
            }
            dir => {
                if build_dir.is_some() {
                    return Err("ui pack: expected one <build-dir>".into());
                }
                build_dir = Some(PathBuf::from(dir));
            }
        }
        i += 1;
    }

    let build_dir = build_dir.ok_or("ui pack: missing <build-dir>")?;
    let is_permissive = manifest_is_permissive(&build_dir);
    if is_permissive && !allow_dev {
        return Err(format!(
            "ui pack: refusing to pack permissive/development build in {} without `--dev` (rebuild strict with `qjsc ui build` or pass `qjsc ui pack --dev`)",
            build_dir.display()
        ));
    }

    let oxc_bytes = std::fs::read(build_dir.join("app.oxc"))
        .map_err(|e| format!("{}: {e}", build_dir.join("app.oxc").display()))?;
    let styles_bin = std::fs::read(build_dir.join("styles.bin"))
        .map_err(|e| format!("{}: {e}", build_dir.join("styles.bin").display()))?;
    let out_pkb = out_pkb.unwrap_or_else(|| build_dir.join("app.pkb"));

    let pkb_bytes = assemble_pkb_bundle_bytes(
        &oxc_bytes,
        &styles_bin,
        pak_path.as_deref(),
        base_pkb_path.as_deref(),
        is_permissive || allow_dev,
    )?;

    if let Some(parent) = out_pkb.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&out_pkb, &pkb_bytes).map_err(|e| format!("{}: {e}", out_pkb.display()))?;
    println!(
        "qjsc ui pack: wrote {} ({} B, mode={}, oxbc={} B, styles={} B)",
        out_pkb.display(),
        pkb_bytes.len(),
        if is_permissive || allow_dev {
            "dev"
        } else {
            "release"
        },
        oxc_bytes.len(),
        styles_bin.len()
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_new(args: &[String]) -> Result<ExitCode, String> {
    let mut template = "blank";
    let mut dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--template" | "-t" => {
                i += 1;
                template = args
                    .get(i)
                    .ok_or("--template requires `blank` or `stopwatch`")?
                    .as_str();
            }
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui new: unknown option: {other}"));
            }
            name => {
                if dir.is_some() {
                    return Err("ui new: expected one <dir>".into());
                }
                dir = Some(PathBuf::from(name));
            }
        }
        i += 1;
    }
    let dir = dir.ok_or("ui new: missing <dir>")?;
    if dir.exists() {
        return Err(format!("ui new: {} already exists", dir.display()));
    }
    if template != "blank" && template != "stopwatch" {
        return Err(format!(
            "ui new: unknown template `{template}` (choose `blank` or `stopwatch`)"
        ));
    }

    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let app_tsx = if template == "stopwatch" {
        "\
import { defineApp, tx, type Draft, type Focus, type Fx, type Sub, port, command, View, Text } from \"perceus-ui\";

export const Buzzer = port(\"m5.buzzer\", {
  beep: command<[hz: number, ms: number]>(),
});

interface Model {
  running: boolean;
  elapsedMs: number;
}

export const init = (): Model => ({ running: false, elapsedMs: 0 });

export const toggle = tx((m: Draft<Model>, fx: Fx) => {
  m.running = !m.running;
  fx.send(Buzzer.beep(880, 40));
});

export const reset = tx((m: Draft<Model>) => {
  m.running = false;
  m.elapsedMs = 0;
});

export const tickClock = tx((m: Draft<Model>, dtMs: number) => {
  if (m.running) m.elapsedMs = m.elapsedMs + dtMs;
});

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button(\"A\", () => toggle(m));
  sub.button(\"B\", () => reset(m));
  if (m.running) {
    sub.every(16, () => tickClock(m, 16));
  }
}

function App(m: Focus<Model>) {
  const secs = (m.elapsedMs / 1000) | 0;
  return (
    <View class=\"w-[466px] h-[466px] rounded-full bg-slate-950 flex flex-col items-center justify-center gap-4\">
      <Text class=\"text-xs text-slate-400\">M5Stack StopWatch</Text>
      <Text class=\"text-4xl font-bold text-emerald-400\">{`${secs}s`}</Text>
      <View class=\"flex flex-row gap-3\">
        <View class=\"px-4 py-2 rounded-xl bg-emerald-600 active:bg-emerald-500\" onPress={() => toggle(m)}>
          <Text class=\"text-white\">{m.running ? \"Pause\" : \"Start\"}</Text>
        </View>
        <View class=\"px-4 py-2 rounded-xl bg-slate-800 active:bg-slate-700\" onPress={() => reset(m)}>
          <Text class=\"text-slate-200\">Reset</Text>
        </View>
      </View>
    </View>
  );
}

export default defineApp({ init, view: App, subscriptions });
"
    } else {
        "\
import { defineApp, tx, type Draft, type Focus, View, Text } from \"perceus-ui\";

interface Model {
  count: number;
}

export const init = (): Model => ({ count: 0 });

export const increment = tx((m: Draft<Model>) => {
  m.count += 1;
});

export const reset = tx((m: Draft<Model>) => {
  m.count = 0;
});

function App(m: Focus<Model>) {
  return (
    <View class=\"flex flex-col items-center justify-center w-full h-full bg-slate-950 gap-4\">
      <Text class=\"text-4xl font-bold text-emerald-400\">{`${m.count}`}</Text>
      <View class=\"flex flex-row gap-3\">
        <View class=\"px-4 py-2 rounded-lg bg-emerald-600 active:bg-emerald-500\" onPress={() => increment(m)}>
          <Text class=\"text-white\">Increment</Text>
        </View>
        <View class=\"px-4 py-2 rounded-lg bg-slate-800 active:bg-slate-700\" onPress={() => reset(m)}>
          <Text class=\"text-slate-200\">Reset</Text>
        </View>
      </View>
    </View>
  );
}

export default defineApp({ init, view: App });
"
    };

    std::fs::write(dir.join("app.tsx"), app_tsx).map_err(|e| e.to_string())?;
    println!(
        "qjsc ui new: created `{template}` project in {}",
        dir.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn snapshot_tree_mtimes(root: &Path, out: &mut BTreeMap<PathBuf, SystemTime>) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            snapshot_tree_mtimes(&p, out);
        } else if matches!(
            p.extension().and_then(|s| s.to_str()),
            Some("ts" | "tsx" | "js" | "jsx")
        ) && let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
        {
            out.insert(p, mtime);
        }
    }
}

fn diff_changed_paths(
    prev: &BTreeMap<PathBuf, SystemTime>,
    next: &BTreeMap<PathBuf, SystemTime>,
) -> Vec<PathBuf> {
    let mut changed = Vec::new();
    for (p, mt) in next {
        if prev.get(p) != Some(mt) {
            changed.push(p.clone());
        }
    }
    for p in prev.keys() {
        if !next.contains_key(p) {
            changed.push(p.clone());
        }
    }
    changed
}

fn push_dev_bundle_to_target(
    target: &str,
    oxc_bytes: &[u8],
    styles_bin: &[u8],
    backend: &str,
    finding_count: usize,
    schema: &str,
    encoded_model: &str,
) -> Result<String, String> {
    let pkb_bytes = assemble_pkb_bundle_bytes(oxc_bytes, styles_bin, None, None, true)?;
    let (is_device, raw_path) = if let Some(rest) = target.strip_prefix("device:") {
        (true, Path::new(rest))
    } else if let Some(rest) = target.strip_prefix("sim:") {
        (false, Path::new(rest))
    } else if target.starts_with("/dev/") {
        (true, Path::new(target))
    } else {
        (false, Path::new(target))
    };

    if is_device {
        // Frame PocketJS hot-push packet (`PKPS` v1 + u32 pkb_len + u32 model_len + pkb + model_utf8)
        let model_bytes = encoded_model.as_bytes();
        let mut frame = Vec::with_capacity(16 + pkb_bytes.len() + model_bytes.len());
        frame.extend_from_slice(b"PKPS");
        frame.extend_from_slice(&1u32.to_le_bytes());
        frame.extend_from_slice(&(pkb_bytes.len() as u32).to_le_bytes());
        frame.extend_from_slice(&(model_bytes.len() as u32).to_le_bytes());
        frame.extend_from_slice(&pkb_bytes);
        frame.extend_from_slice(model_bytes);

        let mut port = std::fs::OpenOptions::new()
            .write(true)
            .open(raw_path)
            .map_err(|e| format!("device push target {}: {e}", raw_path.display()))?;
        port.write_all(&frame)
            .and_then(|()| port.flush())
            .map_err(|e| format!("device push write {}: {e}", raw_path.display()))?;
        Ok(format!(
            "device:{} ({} B PKPS packet)",
            raw_path.display(),
            frame.len()
        ))
    } else {
        std::fs::create_dir_all(raw_path)
            .map_err(|e| format!("simulator push dir {}: {e}", raw_path.display()))?;
        std::fs::write(raw_path.join("app.pkb"), &pkb_bytes)
            .map_err(|e| format!("{}/app.pkb: {e}", raw_path.display()))?;
        std::fs::write(raw_path.join("app.oxc"), oxc_bytes)
            .map_err(|e| format!("{}/app.oxc: {e}", raw_path.display()))?;
        std::fs::write(raw_path.join("styles.bin"), styles_bin)
            .map_err(|e| format!("{}/styles.bin: {e}", raw_path.display()))?;
        let mut esc_schema = String::new();
        for ch in schema.chars() {
            if ch == '"' || ch == '\\' {
                esc_schema.push('\\');
            }
            esc_schema.push(ch);
        }
        let reload_meta = format!(
            "{{\"schema\":\"{esc_schema}\",\"backend\":\"{backend}\",\"findingCount\":{finding_count},\"pkbBytes\":{},\"model\":{}}}\n",
            pkb_bytes.len(),
            if encoded_model.starts_with('{') || encoded_model.starts_with('[') {
                encoded_model.to_owned()
            } else {
                format!("{encoded_model:?}")
            }
        );
        std::fs::write(raw_path.join("hot-reload.json"), reload_meta)
            .map_err(|e| format!("{}/hot-reload.json: {e}", raw_path.display()))?;
        Ok(format!(
            "sim:{} (app.pkb={} B)",
            raw_path.display(),
            pkb_bytes.len()
        ))
    }
}

fn cmd_dev(args: &[String]) -> Result<ExitCode, String> {
    // `D17` / `Quality & Tooling §1, §3–§4`: permissive by default (`--strict` override),
    // incremental rebuild reporting finding count & active backend, `encode` -> `schema` -> `decode`/`migrate`,
    // 4-channel DevTools JSON-lines stream, stateless checkpoint+tape time travel, and simulator/device push.
    let mut once = false;
    let mut strict = false;
    let mut poll_ms: u64 = 250;
    let mut frames: usize = 5;
    let mut devtools_stdout = false;
    let mut devtools_file: Option<PathBuf> = None;
    let mut time_travel_frame: Option<usize> = None;
    let mut push_target: Option<String> = None;
    let mut entry: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--once" => once = true,
            "--strict" => strict = true,
            "--no-strict" => strict = false,
            "--devtools" => devtools_stdout = true,
            "--devtools-jsonl" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--devtools-jsonl requires a file path or `-`")?;
                if v == "-" {
                    devtools_stdout = true;
                } else {
                    devtools_file = Some(PathBuf::from(v));
                }
            }
            "--time-travel" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--time-travel requires a target frame index")?;
                time_travel_frame = Some(
                    v.parse::<usize>()
                        .map_err(|_| format!("invalid --time-travel frame: {v}"))?,
                );
            }
            "--push" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--push requires a simulator directory or device path")?;
                push_target = Some(v.clone());
            }
            "--poll-ms" => {
                i += 1;
                let v = args.get(i).ok_or("--poll-ms requires milliseconds")?;
                poll_ms = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --poll-ms: {v}"))?;
            }
            "--frames" => {
                i += 1;
                let v = args.get(i).ok_or("--frames requires a count")?;
                frames = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --frames: {v}"))?;
            }
            "-h" | "--help" => {
                println!("{UI_USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return Err(format!("ui dev: unknown option: {other}"));
            }
            path => {
                if entry.is_some() {
                    return Err("ui dev: expected one <entry.tsx>".into());
                }
                entry = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }
    let entry = entry.ok_or("ui dev: missing <entry.tsx>")?;
    let watch_dir = entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let opts = UiBuildOptions {
        check: UiCheckOptions {
            packages_root: auto_packages_root(&entry),
            strict_mode: strict,
            ..UiCheckOptions::default()
        },
        verify_perceus_ownership: true,
        ..UiBuildOptions::default()
    };

    let collect_devtools = devtools_stdout || devtools_file.is_some();
    if let Some(ref fpath) = devtools_file {
        if let Some(par) = fpath.parent()
            && !par.as_os_str().is_empty()
        {
            std::fs::create_dir_all(par).map_err(|e| e.to_string())?;
        }
        let _ = std::fs::remove_file(fpath);
    }

    let mut prev_schema: Option<String> = None;
    let mut prev_model: Option<String> = None;

    let run_cycle = |prev_s: &mut Option<String>,
                     prev_m: &mut Option<String>,
                     changed_files: &[PathBuf]|
     -> bool {
        if !changed_files.is_empty() {
            let names: Vec<String> = changed_files
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            println!(
                "qjsc ui dev: rebuilding changed module(s): {}",
                names.join(", ")
            );
        }
        match build_ui_entry(&entry, &opts) {
            Ok(built) => {
                if !built.diagnostics.is_empty() {
                    eprint!("{}", format_human_diagnostics(&built.diagnostics));
                }
                let backend = &built.build_report.backend;
                let findings = built.build_report.finding_count;
                match dev_reload_cycle_detailed(
                    &built.oxc_bytes,
                    Some(&built.styles_bin),
                    prev_s.as_deref(),
                    prev_m.as_deref(),
                    frames,
                    collect_devtools,
                ) {
                    Ok(outcome) => {
                        let restored = matches!(
                            outcome.disposition,
                            ui_host::ReloadDisposition::DecodedSameSchema
                                | ui_host::ReloadDisposition::MigratedFromOldSchema
                        );
                        let disp_label = match outcome.disposition {
                            ui_host::ReloadDisposition::FreshInit => "fresh_init",
                            ui_host::ReloadDisposition::DecodedSameSchema => "decoded_same_schema",
                            ui_host::ReloadDisposition::MigratedFromOldSchema => "migrated",
                            ui_host::ReloadDisposition::FallbackInitNoMigrate => {
                                println!(
                                    "qjsc ui dev [notice]: schema changed ({} -> {}) with no `migrate` defined; restarted from `init()`",
                                    prev_s.as_deref().unwrap_or("<none>"),
                                    outcome.schema
                                );
                                "fallback_init_no_migrate"
                            }
                        };
                        println!(
                            "qjsc ui dev: mounted {} (backend={backend}, findings={findings}, schema={}, reload={disp_label}, restored_model={restored}, checksum=0x{:016x}, model={})",
                            entry.display(),
                            outcome.schema,
                            outcome.scene_checksum,
                            outcome.encoded_model
                        );

                        if collect_devtools {
                            if devtools_stdout {
                                for line in &outcome.devtools_jsonl {
                                    println!("{line}");
                                }
                            }
                            if let Some(ref fpath) = devtools_file
                                && let Ok(mut fh) = std::fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(fpath)
                            {
                                for line in &outcome.devtools_jsonl {
                                    let _ = writeln!(fh, "{line}");
                                }
                            }
                        }

                        if let Some(tt_frame) = time_travel_frame {
                            match time_travel_from_checkpoint(
                                &built.oxc_bytes,
                                Some(&built.styles_bin),
                                &outcome.checkpoint_encoded_model,
                                &outcome.tape_text,
                                tt_frame,
                            ) {
                                Ok((replayed, tt_ck, tt_model)) => {
                                    println!(
                                        "qjsc ui dev [time-travel]: frame=#{replayed} checksum=0x{tt_ck:016x} model={tt_model}"
                                    );
                                }
                                Err(err) => {
                                    eprintln!("qjsc ui dev [time-travel] error: {err}");
                                    return false;
                                }
                            }
                        }

                        if let Some(ref target) = push_target {
                            match push_dev_bundle_to_target(
                                target,
                                &built.oxc_bytes,
                                &built.styles_bin,
                                backend,
                                findings,
                                &outcome.schema,
                                &outcome.encoded_model,
                            ) {
                                Ok(desc) => println!("qjsc ui dev [push]: {desc}"),
                                Err(err) => {
                                    eprintln!("qjsc ui dev [push] warning: {err}");
                                    if once {
                                        return false;
                                    }
                                }
                            }
                        }

                        *prev_s = Some(outcome.schema);
                        *prev_m = Some(outcome.encoded_model);
                        true
                    }
                    Err(err) => {
                        eprintln!("qjsc ui dev: runtime error: {err}");
                        false
                    }
                }
            }
            Err(diags) => {
                eprint!("{}", format_human_diagnostics(&diags));
                false
            }
        }
    };

    let first_ok = run_cycle(&mut prev_schema, &mut prev_model, &[]);
    if once {
        let second_ok = run_cycle(&mut prev_schema, &mut prev_model, &[]);
        return Ok(if first_ok && second_ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }

    let mut last_mtimes = BTreeMap::new();
    snapshot_tree_mtimes(&watch_dir, &mut last_mtimes);
    println!(
        "qjsc ui dev: watching {} for changes (Ctrl-C to stop)...",
        watch_dir.display()
    );
    loop {
        std::thread::sleep(Duration::from_millis(poll_ms.max(50)));
        let mut next_mtimes = BTreeMap::new();
        snapshot_tree_mtimes(&watch_dir, &mut next_mtimes);
        if next_mtimes != last_mtimes {
            let changed = diff_changed_paths(&last_mtimes, &next_mtimes);
            last_mtimes = next_mtimes;
            let _ = run_cycle(&mut prev_schema, &mut prev_model, &changed);
        }
    }
}
