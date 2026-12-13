//! `qjsc ui` subcommands for Perceus-UI v1 (`check`, `build`, `test`, `inspect`, `new`, `dev`).
//!
//! Per `docs/perceus-ui/design.md` `D11` and `D20`, `qjsc ui` compiles application code and
//! numbers class names (`styles.json`). Style-table generation, asset baking, and `.pkb`
//! bundling belong to PocketJS's tools, and there is no `pack` or `replay` subcommand.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use quickjs_oxide::engine::api::ui::{
    HostEncoding, StyleVocabulary, UiBuildOptions, UiCheckOptions, UiDiagnostic, UiDiagnosticKind,
    UiSeverity, build_ui_entry, build_ui_reference_entry, check_ui_entry,
    dev_reload_cycle_detailed, diagnostics_to_json, inspect_styles_json, inspect_ui_products,
    run_headless_oxc_smoke, ui_host,
};

pub const UI_USAGE: &str = "\
usage: qjsc ui <subcommand> [options]

subcommands:
  check [--json] [--strict|--no-strict] [--style-vocabulary <file>] <entry.tsx>
      parse, link, and run all static checks (permissive by default)
  build <entry.tsx> -o <dir> [--strict|--no-strict] [--style-vocabulary <file>] [--backend direct|cmdbuf] [--no-perceus] [--no-dirty-bits] [--reference] [--print-ir] [--emit-ts]
      compile an application into app.oxc, styles.json, manifest.json, and build-report (strict by default)
  test [entry.tsx|dir] [--strict|--no-strict] [--frames N]
      run headless Protocol v1 smoke and Layer 3 semantic differential tests (permissive by default)
  inspect <build-dir|app.oxc|styles.json> [--json]
      summarize bytecode image, styles.json, and capabilities
  new <dir> [--template blank|stopwatch] [--force]
      scaffold a Perceus-UI v1 project from a built-in template
  dev <entry.tsx> [--strict|--no-strict] [--once] [--poll-ms N] [--frames N] [--devtools] [--devtools-jsonl FILE|-] [--push DIR]
      watch source files, rebuild incrementally, hand artifacts to simulator/device tools, and hot-reload preserving/migrating Model";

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
        "inspect" => cmd_inspect(rest),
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

fn load_style_vocabulary(path: Option<&Path>) -> Result<Option<StyleVocabulary>, String> {
    let Some(p) = path else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(p)
        .map_err(|e| format!("--style-vocabulary {}: {e}", p.display()))?;
    let vocab = StyleVocabulary::parse(&raw)
        .map_err(|e| format!("--style-vocabulary {}: {e}", p.display()))?;
    Ok(Some(vocab))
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

fn count_findings(diags: &[UiDiagnostic]) -> usize {
    diags
        .iter()
        .filter(|d| d.kind == UiDiagnosticKind::Finding)
        .count()
}

fn cmd_check(args: &[String]) -> Result<ExitCode, String> {
    let mut json = false;
    let mut strict = false;
    let mut packages_root: Option<PathBuf> = None;
    let mut style_vocab_path: Option<PathBuf> = None;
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
            "--style-vocabulary" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or("--style-vocabulary requires a vocabulary file path")?;
                style_vocab_path = Some(PathBuf::from(p));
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
    let style_vocabulary = load_style_vocabulary(style_vocab_path.as_deref())?;
    let opts = UiCheckOptions {
        packages_root: packages_root.or_else(|| auto_packages_root(&entry)),
        strict_mode: strict,
        style_vocabulary,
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
                "qjsc ui check: {} OK (mode=permissive, {} finding(s))",
                entry.display(),
                count_findings(&diags)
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
    let mut style_vocab_path: Option<PathBuf> = None;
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
            "--style-vocabulary" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or("--style-vocabulary requires a vocabulary file path")?;
                style_vocab_path = Some(PathBuf::from(p));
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
    let style_vocabulary = load_style_vocabulary(style_vocab_path.as_deref())?;
    let mut check_opts = UiCheckOptions {
        packages_root: packages_root.or_else(|| auto_packages_root(&entry)),
        strict_mode: strict,
        style_vocabulary,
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
    let styles_path = out_dir.join("styles.json");
    let app_manifest_path = out_dir.join("manifest.json");
    let report_json_path = out_dir.join("build-report.json");
    let report_txt_path = out_dir.join("build-report.txt");

    std::fs::write(&oxc_path, &products.oxc_bytes)
        .map_err(|e| format!("{}: {e}", oxc_path.display()))?;
    std::fs::write(&styles_path, &products.styles_json)
        .map_err(|e| format!("{}: {e}", styles_path.display()))?;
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
        "qjsc ui build: {} -> {} (mode={}, backend={}, findings={}, schema={}, app.oxc={} B, styles.json={} B, perceus_fns={})",
        entry.display(),
        out_dir.display(),
        if strict { "strict" } else { "permissive" },
        products.build_report.backend,
        products.build_report.finding_count,
        products.build_report.schema_hash,
        products.oxc_bytes.len(),
        products.styles_json.len(),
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
    let mut frames: usize = 30;
    let mut strict = false;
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
        println!(
            "PASS {} (mount=0x{:016x}, final=0x{:016x}, frames={}, skipped_idle={}, gc={})",
            target.display(),
            outcome.mount_checksum,
            outcome.final_checksum,
            outcome.frames_run,
            outcome.idle_frames_skipped,
            outcome.gc_collections,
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

        match run_headless_oxc_smoke(&opt_build.oxc_bytes, None, ref_oxc_opt.as_deref(), frames) {
            Ok(outcome) => {
                println!(
                    "PASS {} (backend={}, findings={}, final=0x{:016x}, frames={}, skipped_idle={}, gc={})",
                    entry.display(),
                    opt_build.build_report.backend,
                    opt_build.build_report.finding_count,
                    outcome.final_checksum,
                    outcome.frames_run,
                    outcome.idle_frames_skipped,
                    outcome.gc_collections,
                );
            }
            Err(err) => {
                eprintln!("FAIL {}: {err}", entry.display());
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
    let target = target.ok_or("ui inspect: missing <build-dir|app.oxc|styles.json>")?;

    if target.is_dir() {
        let oxc = std::fs::read(target.join("app.oxc"))
            .map_err(|e| format!("{}: {e}", target.join("app.oxc").display()))?;
        let styles = std::fs::read_to_string(target.join("styles.json")).ok();
        let manifest = std::fs::read_to_string(target.join("manifest.json")).ok();
        let report = inspect_ui_products(&oxc, styles.as_deref(), manifest.as_deref())?;
        if json {
            println!("{}", report.to_json());
        } else {
            println!("{}", report.to_human_string());
            if let Ok(full_txt) = std::fs::read_to_string(target.join("build-report.txt")) {
                println!("\n{full_txt}");
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    if target.extension().and_then(|s| s.to_str()) == Some("json") {
        let text =
            std::fs::read_to_string(&target).map_err(|e| format!("{}: {e}", target.display()))?;
        let summary = inspect_styles_json(&text)?;
        if json {
            println!(
                "{{\"version\":{},\"entryCount\":{},\"imageCount\":{},\"bytes\":{}}}",
                summary.version, summary.entry_count, summary.image_count, summary.bytes
            );
        } else {
            println!(
                "styles.json v{}: {} numbered style entries, {} images ({} B)",
                summary.version, summary.entry_count, summary.image_count, summary.bytes
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    let bytes = std::fs::read(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    let report = inspect_ui_products(&bytes, None, None)?;
    if json {
        println!("{}", report.to_json());
    } else {
        println!("{}", report.to_human_string());
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_new(args: &[String]) -> Result<ExitCode, String> {
    let mut template = "blank";
    let mut force = false;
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
            "--force" | "-f" => {
                force = true;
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
    if !matches!(template, "blank" | "stopwatch") {
        return Err(format!(
            "ui new: unknown template `{template}` (expected `blank` or `stopwatch`)"
        ));
    }
    let app_path = dir.join("app.tsx");
    if app_path.exists() && !force {
        return Err(format!(
            "ui new: refusing to overwrite existing {} (pass --force to overwrite)",
            app_path.display()
        ));
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;

    let app_tsx = if template == "stopwatch" {
        r#"import {
  defineApp,
  tx,
  cx,
  View,
  Text,
  type Draft,
  type Focus,
  type Sub,
} from "perceus-ui";

interface Model {
  running: boolean;
  elapsedMs: number;
  laps: number;
}

function init(): Model {
  return { running: false, elapsedMs: 0, laps: 0 };
}

const toggle = tx((m: Draft<Model>) => {
  m.running = !m.running;
});

const tick = tx((m: Draft<Model>) => {
  m.elapsedMs += 100;
});

const reset = tx((m: Draft<Model>) => {
  m.running = false;
  m.elapsedMs = 0;
  m.laps = 0;
});

function subscriptions(m: Focus<Model>, sub: Sub) {
  if (m.running) {
    sub.every(100, () => tick(m));
  }
  sub.button("A", () => toggle(m), { on: "press" });
  sub.button("B", () => reset(m), { on: "press" });
}

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col items-center justify-center w-full h-full bg-slate-950 gap-4">
      <Text class="text-2xl text-white">{`${m.elapsedMs} ms`}</Text>
      <View class="flex flex-row gap-3">
        <View
          class={cx("px-4 py-2 rounded-lg", m.running ? "bg-rose-600" : "bg-emerald-600")}
          onPress={() => toggle(m)}
        >
          <Text class="text-white">{m.running ? "Stop" : "Start"}</Text>
        </View>
        <View class="px-4 py-2 rounded-lg bg-slate-800 active:bg-slate-700" onPress={() => reset(m)}>
          <Text class="text-slate-200">Reset</Text>
        </View>
      </View>
    </View>
  );
}

export default defineApp({ init, view: App, subscriptions });
"#
    } else {
        r#"import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";

interface Model {
  count: number;
}

function init(): Model {
  return { count: 0 };
}

const inc = tx((m: Draft<Model>) => {
  m.count += 1;
});

const reset = tx((m: Draft<Model>) => {
  m.count = 0;
});

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col items-center justify-center w-full h-full bg-slate-950 gap-4">
      <Text class="text-2xl text-white">{`Count: ${m.count}`}</Text>
      <View class="flex flex-row gap-3">
        <View class="px-4 py-2 rounded-lg bg-blue-600 active:bg-blue-700" onPress={() => inc(m)}>
          <Text class="text-white">+1</Text>
        </View>
        <View class="px-4 py-2 rounded-lg bg-slate-800 active:bg-slate-700" onPress={() => reset(m)}>
          <Text class="text-slate-200">Reset</Text>
        </View>
      </View>
    </View>
  );
}

export default defineApp({ init, view: App });
"#
    };

    std::fs::write(&app_path, app_tsx).map_err(|e| e.to_string())?;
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

#[allow(clippy::too_many_arguments)]
fn write_dev_handoff_dir(
    target: &str,
    oxc_bytes: &[u8],
    styles_json: &str,
    app_manifest_json: &str,
    backend: &str,
    finding_count: usize,
    schema: &str,
    encoded_model: &str,
) -> Result<String, String> {
    let raw_path = target
        .strip_prefix("sim:")
        .or_else(|| target.strip_prefix("device:"))
        .map(Path::new)
        .unwrap_or_else(|| Path::new(target));

    std::fs::create_dir_all(raw_path)
        .map_err(|e| format!("dev handoff dir {}: {e}", raw_path.display()))?;
    std::fs::write(raw_path.join("app.oxc"), oxc_bytes)
        .map_err(|e| format!("{}/app.oxc: {e}", raw_path.display()))?;
    std::fs::write(raw_path.join("styles.json"), styles_json)
        .map_err(|e| format!("{}/styles.json: {e}", raw_path.display()))?;
    std::fs::write(raw_path.join("manifest.json"), app_manifest_json)
        .map_err(|e| format!("{}/manifest.json: {e}", raw_path.display()))?;
    let mut esc_schema = String::new();
    for ch in schema.chars() {
        if ch == '"' || ch == '\\' {
            esc_schema.push('\\');
        }
        esc_schema.push(ch);
    }
    let reload_meta = format!(
        "{{\"schema\":\"{esc_schema}\",\"backend\":\"{backend}\",\"findingCount\":{finding_count},\"oxcBytes\":{},\"stylesJsonBytes\":{},\"model\":{}}}\n",
        oxc_bytes.len(),
        styles_json.len(),
        if encoded_model.starts_with('{') || encoded_model.starts_with('[') {
            encoded_model.to_owned()
        } else {
            format!("{encoded_model:?}")
        }
    );
    std::fs::write(raw_path.join("hot-reload.json"), reload_meta)
        .map_err(|e| format!("{}/hot-reload.json: {e}", raw_path.display()))?;
    Ok(format!(
        "{} (app.oxc={} B, styles.json={} B)",
        raw_path.display(),
        oxc_bytes.len(),
        styles_json.len()
    ))
}

fn cmd_dev(args: &[String]) -> Result<ExitCode, String> {
    let mut once = false;
    let mut strict = false;
    let mut poll_ms: u64 = 250;
    let mut frames: usize = 5;
    let mut devtools_stdout = false;
    let mut devtools_file: Option<PathBuf> = None;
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
            "--push" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--push requires a handoff directory path")?;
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
                    None,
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

                        if let Some(ref target) = push_target {
                            match write_dev_handoff_dir(
                                target,
                                &built.oxc_bytes,
                                &built.styles_json,
                                &built.app_manifest_json,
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
