//! `qjsc`: offline compiler, Perceus-UI TSX bundler, and snapshot exporter for quickjs-oxide.
//!
//! Compiles JavaScript, TypeScript, or Perceus-UI TSX applications into portable `.oxc`
//! bytecode images (`qjsc -o app.oxc app.tsx`) or exports quiescent `.oxs`
//! heap snapshots (`qjsc --snapshot -o realm.oxs [init.js]`) for execution
//! with `qjs-rt` or `qjs`.

use quickjs_oxide::QUICKJS_COMPAT_VERSION;
use quickjs_oxide::engine::api::core::{
    DebugInfoMode, EvalOptions, QjsHelpers, Runtime, RuntimeError, RuntimeOptions, SnapshotOptions,
    declare_thread_stack,
};
use quickjs_oxide::engine::api::image::{compile_script_image_with_diagnostics, is_script_image};
use quickjs_oxide::engine::api::ui::{UiBundleOptions, UiTarget, bundle_perceus_ui_file};
use quickjs_oxide_host::SystemHost;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(debug_assertions)]
const COMPILE_STACK_SIZE: usize = 256 * 1024 * 1024;
#[cfg(not(debug_assertions))]
const COMPILE_STACK_SIZE: usize = 32 * 1024 * 1024;

const USAGE: &str = "\
usage: qjsc [options] [-o OUT] <input.js|input.ts|input.tsx>
       qjsc --snapshot [options] -o <out.oxs> [preload.js|preload.ts|preload.tsx|preload.oxc]

  -o, --output OUT          output file path (default: <input>.oxc for script mode)
      --snapshot            export a quiescent .oxs heap snapshot instead of .oxc
      --typescript          force direct TypeScript parsing and type specialization
      --ui                  bundle and lower Perceus-UI (TSX + Composable FBIP Elm + tw);
                            automatically enabled for .tsx and .jsx inputs
      --ui-target TARGET    Perceus-UI property namespace: generic (default) or pocket
      --ui-runtime PATH     explicit path to perceus-ui src/index.ts
      --style-base N        starting integer styleId for Tailwind classes (default: 100)
      --strip-types         strip TypeScript annotations after --ui lowering
      --emit-styles PATH    write compiled Tailwind styles.json to PATH (--ui)
      --emit-ts PATH        write lowered TypeScript/JavaScript bundle to PATH (--ui)
      --bundle-only         stop after --emit-ts / --emit-styles without writing .oxc
      --perceus-warn        print Perceus and PackedStruct fallback warnings to stderr
      --perceus-report      print per-function Perceus lowering summary to stderr
  -s, --strip-debug         strip all debug information and function source text
      --strip-source        strip only function source text
      --std                 install load/read helpers into the snapshot (--snapshot)
  -v, --version             show version and compatibility target
  -h, --help                show this help message";

#[derive(Clone, Debug)]
struct Options {
    output: Option<PathBuf>,
    snapshot: bool,
    typescript: bool,
    ui: bool,
    ui_target: UiTarget,
    ui_runtime: Option<PathBuf>,
    style_base: i32,
    strip_types: bool,
    emit_styles: Option<PathBuf>,
    emit_ts: Option<PathBuf>,
    bundle_only: bool,
    perceus_warn: bool,
    perceus_report: bool,
    debug_info: DebugInfoMode,
    std: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            output: None,
            snapshot: false,
            typescript: false,
            ui: false,
            ui_target: UiTarget::Generic,
            ui_runtime: None,
            style_base: 100,
            strip_types: false,
            emit_styles: None,
            emit_ts: None,
            bundle_only: false,
            perceus_warn: false,
            perceus_report: false,
            debug_info: DebugInfoMode::Full,
            std: false,
        }
    }
}

fn parse_ui_target(raw: &str) -> Result<UiTarget, String> {
    match raw {
        "generic" => Ok(UiTarget::Generic),
        "pocket" => Ok(UiTarget::Pocket),
        other => Err(format!(
            "unknown --ui-target `{other}` (expected `generic` or `pocket`)"
        )),
    }
}

fn is_ui_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tsx") || ext.eq_ignore_ascii_case("jsx"))
}

fn version() -> ExitCode {
    println!(
        "qjsc {} (QuickJS {} compatibility target)",
        env!("CARGO_PKG_VERSION"),
        QUICKJS_COMPAT_VERSION
    );
    ExitCode::SUCCESS
}

fn run_on_compile_stack(task: impl FnOnce() -> ExitCode + Send + 'static) -> ExitCode {
    let handle = match std::thread::Builder::new()
        .name("qjsc-compile".to_owned())
        .stack_size(COMPILE_STACK_SIZE)
        .spawn(|| {
            declare_thread_stack(COMPILE_STACK_SIZE);
            task()
        }) {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("qjsc: unable to start compiler thread: {error}");
            return ExitCode::from(1);
        }
    };
    match handle.join() {
        Ok(code) => code,
        Err(_) => ExitCode::from(101),
    }
}

fn main() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match parse_and_run(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("qjsc: {message}");
            ExitCode::from(2)
        }
    }
}

fn parse_and_run(args: &[String]) -> Result<ExitCode, String> {
    let mut options = Options::default();
    let mut inputs = Vec::new();
    let mut index = 0;
    let mut end_of_options = false;

    while index < args.len() {
        let arg = &args[index];
        index += 1;
        if end_of_options || !arg.starts_with('-') || arg == "-" {
            inputs.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => end_of_options = true,
            "-o" | "--output" => {
                let path = args
                    .get(index)
                    .ok_or_else(|| format!("{arg} requires an output path"))?;
                options.output = Some(PathBuf::from(path));
                index += 1;
            }
            "--snapshot" => options.snapshot = true,
            "--typescript" => options.typescript = true,
            "--ui" => options.ui = true,
            "--ui-target" => {
                let raw = args
                    .get(index)
                    .ok_or("--ui-target requires `generic` or `pocket`")?;
                options.ui_target = parse_ui_target(raw)?;
                options.ui = true;
                index += 1;
            }
            "--ui-runtime" => {
                let path = args.get(index).ok_or("--ui-runtime requires a path")?;
                options.ui_runtime = Some(PathBuf::from(path));
                options.ui = true;
                index += 1;
            }
            "--style-base" => {
                let raw = args.get(index).ok_or("--style-base requires an integer")?;
                options.style_base = raw
                    .parse::<i32>()
                    .map_err(|_| format!("invalid --style-base integer `{raw}`"))?;
                options.ui = true;
                index += 1;
            }
            "--strip-types" => {
                options.strip_types = true;
                options.ui = true;
            }
            "--emit-styles" => {
                let path = args
                    .get(index)
                    .ok_or("--emit-styles requires an output path")?;
                options.emit_styles = Some(PathBuf::from(path));
                options.ui = true;
                index += 1;
            }
            "--emit-ts" => {
                let path = args.get(index).ok_or("--emit-ts requires an output path")?;
                options.emit_ts = Some(PathBuf::from(path));
                options.ui = true;
                index += 1;
            }
            "--bundle-only" => {
                options.bundle_only = true;
                options.ui = true;
            }
            "--perceus-warn" => options.perceus_warn = true,
            "--perceus-report" => options.perceus_report = true,
            "-s" | "--strip-debug" => options.debug_info = DebugInfoMode::StripDebug,
            "--strip-source" => options.debug_info = DebugInfoMode::StripSource,
            "--std" => options.std = true,
            "-v" | "--version" => return Ok(version()),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with("--output=") => {
                let val = &other["--output=".len()..];
                if val.is_empty() {
                    return Err("--output= requires an output path".into());
                }
                options.output = Some(PathBuf::from(val));
            }
            other if other.starts_with("--ui-target=") => {
                options.ui_target = parse_ui_target(&other["--ui-target=".len()..])?;
                options.ui = true;
            }
            other if other.starts_with("--ui-runtime=") => {
                let val = &other["--ui-runtime=".len()..];
                if val.is_empty() {
                    return Err("--ui-runtime= requires a path".into());
                }
                options.ui_runtime = Some(PathBuf::from(val));
                options.ui = true;
            }
            other if other.starts_with("--style-base=") => {
                let raw = &other["--style-base=".len()..];
                options.style_base = raw
                    .parse::<i32>()
                    .map_err(|_| format!("invalid --style-base integer `{raw}`"))?;
                options.ui = true;
            }
            other if other.starts_with("--emit-styles=") => {
                let val = &other["--emit-styles=".len()..];
                if val.is_empty() {
                    return Err("--emit-styles= requires an output path".into());
                }
                options.emit_styles = Some(PathBuf::from(val));
                options.ui = true;
            }
            other if other.starts_with("--emit-ts=") => {
                let val = &other["--emit-ts=".len()..];
                if val.is_empty() {
                    return Err("--emit-ts= requires an output path".into());
                }
                options.emit_ts = Some(PathBuf::from(val));
                options.ui = true;
            }
            other if other.starts_with("-o") && other.len() > 2 => {
                options.output = Some(PathBuf::from(&other[2..]));
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }

    if inputs.len() > 1 {
        return Err("expected at most one input file".into());
    }
    if options.bundle_only && options.snapshot {
        return Err("--bundle-only cannot be combined with --snapshot".into());
    }
    if options.bundle_only && options.emit_ts.is_none() && options.emit_styles.is_none() {
        return Err("--bundle-only requires --emit-ts and/or --emit-styles".into());
    }

    if options.snapshot {
        let output = options
            .output
            .clone()
            .ok_or("--snapshot requires -o/--output <out.oxs>")?;
        let input = inputs.into_iter().next();
        return Ok(run_on_compile_stack(move || {
            export_snapshot(input.as_deref(), &output, &options)
        }));
    }

    let Some(input) = inputs.into_iter().next() else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    let output = options
        .output
        .clone()
        .unwrap_or_else(|| default_image_output(Path::new(&input)));
    Ok(run_on_compile_stack(move || {
        compile_image(&input, &output, &options)
    }))
}

fn default_image_output(input: &Path) -> PathBuf {
    input.with_extension("oxc")
}

fn bundle_ui_if_needed(
    input: &str,
    options: &Options,
) -> Result<Option<(Vec<u8>, String, bool)>, ExitCode> {
    let input_path = Path::new(input);
    if !options.ui && !is_ui_extension(input_path) {
        return Ok(None);
    }
    let ui_opts = UiBundleOptions {
        target: options.ui_target,
        style_base: options.style_base,
        strip_types: options.strip_types,
        runtime_entry: options.ui_runtime.clone(),
    };
    let bundled = match bundle_perceus_ui_file(input_path, &ui_opts) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("qjsc: {err}");
            return Err(ExitCode::from(1));
        }
    };
    if let Some(styles_out) = &options.emit_styles
        && let Err(e) = std::fs::write(styles_out, &bundled.styles_json)
    {
        eprintln!("{}: {e}", styles_out.display());
        return Err(ExitCode::from(1));
    }
    if let Some(ts_out) = &options.emit_ts
        && let Err(e) = std::fs::write(ts_out, &bundled.code)
    {
        eprintln!("{}: {e}", ts_out.display());
        return Err(ExitCode::from(1));
    }
    let virtual_name = if options.strip_types {
        input_path
            .with_extension("js")
            .to_string_lossy()
            .into_owned()
    } else {
        input_path
            .with_extension("ts")
            .to_string_lossy()
            .into_owned()
    };
    Ok(Some((
        bundled.code.into_bytes(),
        virtual_name,
        !options.strip_types,
    )))
}

fn compile_image(input: &str, output: &Path, options: &Options) -> ExitCode {
    let ui_res = match bundle_ui_if_needed(input, options) {
        Ok(res) => res,
        Err(code) => return code,
    };
    if options.bundle_only {
        return ExitCode::SUCCESS;
    }

    let (source, effective_name, force_ts) = if let Some((code, vname, ts_mode)) = ui_res {
        (code, vname, ts_mode || options.typescript)
    } else {
        match std::fs::read(input) {
            Ok(source) => (source, input.to_owned(), options.typescript),
            Err(error) => {
                eprintln!("{input}: {error}");
                return ExitCode::from(1);
            }
        }
    };

    let (bytes, diags) = match compile_script_image_with_diagnostics(
        &source,
        &effective_name,
        options.debug_info,
        force_ts,
        options.perceus_warn,
        options.perceus_report,
    ) {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("qjsc: {error}");
            return ExitCode::from(1);
        }
    };
    for line in diags {
        eprintln!("{line}");
    }
    if let Err(error) = std::fs::write(output, &bytes) {
        eprintln!("{}: {error}", output.display());
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn export_snapshot(input: Option<&str>, output: &Path, options: &Options) -> ExitCode {
    let runtime = Runtime::with_host(SystemHost::default(), RuntimeOptions::default());
    let context = runtime.context();
    let setup = (|| -> Result<(), RuntimeError> {
        runtime.set_debug_info_mode(options.debug_info)?;
        runtime.set_perceus_diagnostics(options.perceus_warn, options.perceus_report)?;
        runtime.set_can_block(false)?;
        context.install_qjs_helpers(&QjsHelpers {
            std: options.std,
            script_args: Some(Vec::new()),
        })?;
        Ok(())
    })();
    if let Err(error) = setup {
        eprintln!("qjsc: {error}");
        return ExitCode::from(1);
    }

    if let Some(input) = input {
        let raw_source = match std::fs::read(input) {
            Ok(source) => source,
            Err(error) => {
                eprintln!("{input}: {error}");
                return ExitCode::from(1);
            }
        };
        let (source, effective_name, force_ts) = if is_script_image(&raw_source) {
            (raw_source, input.to_owned(), false)
        } else {
            let ui_res = match bundle_ui_if_needed(input, options) {
                Ok(res) => res,
                Err(code) => return code,
            };
            if let Some((code, vname, ts_mode)) = ui_res {
                (code, vname, ts_mode || options.typescript)
            } else {
                (raw_source, input.to_owned(), options.typescript)
            }
        };
        let outcome = if is_script_image(&source) {
            context.eval_image_bytes(&source)
        } else {
            let mut eval_opts = EvalOptions::new(effective_name);
            if force_ts {
                eval_opts = eval_opts.typescript();
            }
            context.eval_bytes_with_options(&source, &eval_opts)
        };
        match outcome {
            Ok(value) => {
                drop(value);
                loop {
                    match runtime.run_pending_job() {
                        Ok(outcome) if outcome.executed() => {}
                        Ok(_) => break,
                        Err(RuntimeError::Exception(exception)) => {
                            let message = runtime
                                .print_value(&exception)
                                .unwrap_or_else(|_| "JavaScript exception".to_owned());
                            eprintln!("{message}");
                            return ExitCode::from(1);
                        }
                        Err(error) => {
                            eprintln!("qjsc: {error}");
                            return ExitCode::from(1);
                        }
                    }
                }
            }
            Err(RuntimeError::Exception(exception)) => {
                let message = runtime
                    .print_value(&exception)
                    .unwrap_or_else(|_| "JavaScript exception".to_owned());
                eprintln!("{message}");
                return ExitCode::from(1);
            }
            Err(error) => {
                eprintln!("qjsc: {error}");
                return ExitCode::from(1);
            }
        }
    }

    drop(context);
    let snap_opts = SnapshotOptions {
        strip_source: options.debug_info != DebugInfoMode::Full,
    };
    let bytes = match runtime.snapshot(snap_opts) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("qjsc: {error}");
            return ExitCode::from(1);
        }
    };
    if let Err(error) = std::fs::write(output, &bytes) {
        eprintln!("{}: {error}", output.display());
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
