//! Native driver for a precompiled classic script. Its production
//! dependency graph contains no JavaScript source front end.

use oxide_core::bytecode::image::LoadError;
use oxide_core::{HeapError, Kind, Runtime, RuntimeConfig};
use quickjs_oxide_host::CoreSystemHost;
use std::io::Write;
use std::process::ExitCode;

const USAGE: &str = "\
usage: qjs-rt [options] app.oxc [args...]
  Compile a classic script first with qjsc -o app.oxc app.js
      --print-result    print the script completion after draining jobs
      --low-memory      use lazy builtins, compact growth and the low-memory GC policy
      --lazy-builtins   create deferred builtin methods on first read
      --no-lazy-builtins create builtin methods at startup even with --low-memory
      --heap-cap-kib N  cap the managed heap at N KiB
      --memory-report   report the managed heap and code at exit
  -h, --help            show this help
  -v, --version         show the runtime version";

fn main() -> ExitCode {
    // Match qjs's host stack reservation for VM re-entry from native calls
    // and generators. Only the desktop driver creates a thread.
    let stack = if cfg!(debug_assertions) { 256 } else { 32 } << 20;
    let result = std::thread::Builder::new()
        .stack_size(stack)
        .spawn(run)
        .map_err(|e| e.to_string())
        .and_then(|task| {
            task.join()
                .unwrap_or_else(|_| Err("runtime thread panicked".into()))
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("qjs-rt: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut config = RuntimeConfig::default();
    let mut lazy_builtins = None;
    let mut cap = None;
    let mut print = false;
    let mut report = false;
    #[cfg(feature = "local-rc")]
    let mut local_rc = oxide_core::LocalRcMode::Off;
    let input = loop {
        let arg = args.next().ok_or(USAGE)?;
        match arg.as_str() {
            "--" => break args.next().ok_or(USAGE)?,
            "-h" | "--help" => {
                println!("{USAGE}");
                #[cfg(feature = "local-rc")]
                println!("      --local-rc=MODE   local ownership policy (off, shadow, release)");
                return Ok(());
            }
            "-v" | "--version" => {
                println!("qjs-rt {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            #[cfg(feature = "local-rc")]
            arg if arg.starts_with("--local-rc=") => {
                local_rc = arg["--local-rc=".len()..].parse::<oxide_core::LocalRcMode>()?;
            }
            "--low-memory" => config = RuntimeConfig::low_memory(),
            "--lazy-builtins" => lazy_builtins = Some(true),
            "--no-lazy-builtins" => lazy_builtins = Some(false),
            "--heap-cap-kib" => {
                let kib = args
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .and_then(|n| n.checked_mul(1024))
                    .ok_or("invalid heap cap in KiB")?;
                cap = Some(kib);
            }
            "--memory-report" => report = true,
            "--print-result" => print = true,
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ => break arg,
        }
    };
    config.lazy_builtins = lazy_builtins.unwrap_or(config.lazy_builtins);
    if let Some(bytes) = cap {
        config.options.heap.max_bytes = bytes;
    }
    let bytes = std::fs::read(&input).map_err(|e| format!("{input}: {e}"))?;
    let mut rt =
        Runtime::with_host_config(config, Box::<CoreSystemHost>::default()).map_err(heap_error)?;
    #[cfg(feature = "local-rc")]
    rt.set_local_rc_mode(local_rc);
    rt.set_track_rejections(true);
    rt.set_can_block(false);
    let script_args: Vec<_> = std::iter::once(input.clone()).chain(args).collect();
    rt.install_qjs_helpers(Some(&script_args))
        .map_err(heap_error)?;
    let script = rt.load_image(&bytes).map_err(|error| match error {
        LoadError::Heap(err) => heap_error(err),
        LoadError::Rejected(err) => format!("{input}: {err} (compile with qjsc)"),
    })?;
    drop(bytes);
    let result = execute(&mut rt, script, print);
    if report {
        eprint!("{}", rt.memory_report());
    }
    result
}

fn heap_error(error: HeapError) -> String {
    format!("InternalError: {error}")
}

fn execute(rt: &mut Runtime, script: oxide_core::ObjectId, print: bool) -> Result<(), String> {
    let result = rt
        .run_script(script)
        .map_err(|throw| rt.print_value(throw.0))?;
    // A job is free to allocate and collect the unrooted completion.
    let held = rt.hold(result);
    let drained = rt.run_jobs();
    let result = rt.held(held);
    rt.release(held);
    drained.map_err(|throw| rt.print_value(throw.0))?;
    if !rt.unhandled_rejections().is_empty() {
        let mut err = std::io::stderr().lock();
        for i in 0..rt.unhandled_rejections().len() {
            let promise = rt.unhandled_rejections()[i];
            if let Some((_, reason)) = rt.promise_state(promise) {
                let _ = err.write_all(b"Possibly unhandled promise rejection: ");
                let _ = err.write_all(&rt.print_value_bytes(reason));
                let _ = err.write_all(b"\n");
            }
        }
        return Err("unhandled rejection".into());
    }
    if print {
        let text = match result.kind() {
            Kind::Object => "[object Object]".to_owned(),
            Kind::Symbol => "Symbol()".to_owned(),
            _ => rt
                .display(result)
                .map_err(|throw| rt.print_value(throw.0))?,
        };
        println!("{text}");
    }
    Ok(())
}
