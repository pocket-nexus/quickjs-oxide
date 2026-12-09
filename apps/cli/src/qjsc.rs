//! `qjsc`: offline compiler and snapshot exporter for quickjs-oxide.
//!
//! Compiles JavaScript or TypeScript classic scripts into portable `.oxc`
//! bytecode images (`qjsc -o app.oxc app.ts`) or exports quiescent `.oxs`
//! heap snapshots (`qjsc --snapshot -o realm.oxs [init.js]`) for execution
//! with `qjs-rt` or `qjs`.

use quickjs_oxide::QUICKJS_COMPAT_VERSION;
use quickjs_oxide::engine::api::core::{
    DebugInfoMode, EvalOptions, QjsHelpers, Runtime, RuntimeError, RuntimeOptions, SnapshotOptions,
    declare_thread_stack,
};
use quickjs_oxide::engine::api::image::{compile_script_image_with_ts, is_script_image};
use quickjs_oxide_host::SystemHost;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(feature = "ui")]
mod qjsc_ui;

#[cfg(debug_assertions)]
const COMPILE_STACK_SIZE: usize = 256 * 1024 * 1024;
#[cfg(not(debug_assertions))]
const COMPILE_STACK_SIZE: usize = 32 * 1024 * 1024;

const USAGE: &str = "\
usage: qjsc [options] [-o OUT] <input.js|input.ts>
       qjsc --snapshot [options] -o <out.oxs> [preload.js|preload.ts|preload.oxc]
       qjsc ui <check|build|test|replay|inspect|pack|new|dev> [options]

  -o, --output OUT     output file path (default: <input>.oxc for script mode)
      --snapshot       export a quiescent .oxs heap snapshot instead of .oxc
      --typescript     force direct TypeScript parsing and type specialization
  -s, --strip-debug    strip all debug information and function source text
      --strip-source   strip only function source text
      --std            install load/read helpers into the snapshot (--snapshot)
  -v, --version        show version and compatibility target
  -h, --help           show this help message";

#[derive(Clone, Debug, Default)]
struct Options {
    output: Option<PathBuf>,
    snapshot: bool,
    typescript: bool,
    debug_info: DebugInfoMode,
    std: bool,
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
    if args.first().map(String::as_str) == Some("ui") {
        #[cfg(feature = "ui")]
        {
            let tail = args[1..].to_vec();
            return Ok(run_on_compile_stack(
                move || match qjsc_ui::run_ui_subcommand(&tail) {
                    Ok(code) => code,
                    Err(message) => {
                        eprintln!("qjsc: {message}");
                        ExitCode::from(2)
                    }
                },
            ));
        }
        #[cfg(not(feature = "ui"))]
        {
            return Err(
                "`qjsc ui` requires building quickjs-oxide-cli with `--features ui`".into(),
            );
        }
    }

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
            "-s" | "--strip-debug" => options.debug_info = DebugInfoMode::StripDebug,
            "--strip-source" => options.debug_info = DebugInfoMode::StripSource,
            "--std" => options.std = true,
            "-v" | "--version" => return Ok(version()),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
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

fn compile_image(input: &str, output: &Path, options: &Options) -> ExitCode {
    let source = match std::fs::read(input) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("{input}: {error}");
            return ExitCode::from(1);
        }
    };
    let bytes = match compile_script_image_with_ts(
        &source,
        input,
        options.debug_info,
        options.typescript,
    ) {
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

fn export_snapshot(input: Option<&str>, output: &Path, options: &Options) -> ExitCode {
    let runtime = Runtime::with_host(SystemHost::default(), RuntimeOptions::default());
    let context = runtime.context();
    let setup = (|| -> Result<(), RuntimeError> {
        runtime.set_debug_info_mode(options.debug_info)?;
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
        let source = match std::fs::read(input) {
            Ok(source) => source,
            Err(error) => {
                eprintln!("{input}: {error}");
                return ExitCode::from(1);
            }
        };
        let outcome = if is_script_image(&source) {
            context.eval_image_bytes(&source)
        } else {
            let mut eval_opts = EvalOptions::new(input);
            if options.typescript {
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
