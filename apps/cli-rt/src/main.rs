//! `qjs-rt`: lightweight runtime-only CLI for executing precompiled `.oxc`
//! classic-script code images and `.oxs` heap snapshots without linking the
//! source parser, compiler front end, or embedding facade.

use oxide_core::bytecode::image::{LoadError, has_magic};
use oxide_core::{HeapError, HeapLimits, Kind, Runtime, RuntimeOptions, Value};
use quickjs_oxide_host::CoreSystemHost;
use std::io::Write as _;
use std::process::ExitCode;

const QUICKJS_COMPAT_VERSION: &str = "2026-06-04";

const USAGE: &str = "\
usage: qjs-rt [options] <file.oxc> [args...]
  Execute precompiled quickjs-oxide classic-script bytecode images (.oxc)
  and heap snapshots (.oxs). Compile source with `qjsc`.

      --load-snapshot F    restore the initial runtime from .oxs snapshot F
      --no-unhandled-rejection ignore unhandled promise rejections
      --print-result       print the script completion value
  -q, --quit               initialize the runtime (or load snapshot) and exit
  -v, --version            show version and compatibility target
  -h, --help               show this help message
memory and measurement:
      --low-memory         use the low-memory profile (128 KiB floor, 0.5 growth, 25% compaction)
      --heap-cap-mib N     cap the heap at N MiB
      --min-heap-mib N     reserved heap budget floor in MiB (default 1)
      --min-heap-kib N     reserved heap budget floor in KiB
      --gc-growth F        bytes allocated between collections per live byte (default 2)
      --compact-frag-pct N compact value heap when free slots exceed N% (0 = default heuristic)
      --stack-limit N      registers the register file may hold
      --gc-stats           print the collector's statistics at exit
      --memory-report      print the memory report at exit
      --ic-stats           print the inline-cache report at exit (ic-stats build)
      --gc-stress=N        collect before every N-th allocation (gc-stress build)";

#[derive(Clone, Debug, Default)]
struct Options {
    print_result: bool,
    dump_unhandled_rejection: bool,
    low_memory: bool,
    heap_cap: Option<usize>,
    min_heap: Option<usize>,
    growth: Option<f64>,
    compact_frag_pct: Option<u8>,
    stack_limit: Option<u32>,
    gc_stats: bool,
    memory_report: bool,
    ic_stats: bool,
    gc_stress: Option<u32>,
    load_snapshot: Option<String>,
}

impl Options {
    fn runtime_options(&self) -> RuntimeOptions {
        let defaults = if self.low_memory {
            RuntimeOptions::low_memory()
        } else {
            RuntimeOptions::default()
        };
        RuntimeOptions {
            heap: HeapLimits {
                max_bytes: self.heap_cap.unwrap_or(defaults.heap.max_bytes),
            },
            min_heap: self.min_heap.unwrap_or(defaults.min_heap),
            growth: self.growth.unwrap_or(defaults.growth),
            compact_fragmentation_pct: self
                .compact_frag_pct
                .unwrap_or(defaults.compact_fragmentation_pct),
            stack_limit: self.stack_limit.unwrap_or(defaults.stack_limit),
            ..defaults
        }
    }
}

fn version() -> ExitCode {
    println!(
        "quickjs-oxide-rt {} (QuickJS {} compatibility target)",
        env!("CARGO_PKG_VERSION"),
        QUICKJS_COMPAT_VERSION
    );
    ExitCode::SUCCESS
}

fn parse_count<T: std::str::FromStr>(option: &str, value: Option<&String>) -> Result<T, String> {
    let value = value.ok_or_else(|| format!("{option} requires a value"))?;
    value
        .parse()
        .map_err(|_| format!("invalid value for {option}: {value}"))
}

fn main() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match parse_and_run(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("qjs-rt: {message}");
            ExitCode::from(2)
        }
    }
}

fn parse_and_run(args: &[String]) -> Result<ExitCode, String> {
    let mut options = Options {
        dump_unhandled_rejection: true,
        ..Options::default()
    };
    let mut quit = false;
    let mut index = 0;
    while index < args.len() && args[index].starts_with('-') && args[index] != "-" {
        let option = args[index].clone();
        index += 1;
        match option.as_str() {
            "--" => break,
            "--no-unhandled-rejection" => options.dump_unhandled_rejection = false,
            "--print-result" => options.print_result = true,
            "--version" => return Ok(version()),
            "--help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            "--quit" => quit = true,
            "--gc-stats" => options.gc_stats = true,
            "--memory-report" => options.memory_report = true,
            "--ic-stats" => {
                if !cfg!(feature = "ic-stats") {
                    return Err("--ic-stats needs a build with the ic-stats feature".into());
                }
                options.ic_stats = true;
            }
            "--load-snapshot" => {
                let path = args
                    .get(index)
                    .ok_or("--load-snapshot requires a snapshot path")?;
                options.load_snapshot = Some(path.clone());
                index += 1;
            }
            "--low-memory" => options.low_memory = true,
            "--heap-cap-mib" => {
                let mib: usize = parse_count(&option, args.get(index))?;
                options.heap_cap = Some(mib << 20);
                index += 1;
            }
            "--min-heap-mib" => {
                let mib: usize = parse_count(&option, args.get(index))?;
                options.min_heap = Some(mib << 20);
                index += 1;
            }
            "--min-heap-kib" => {
                let kib: usize = parse_count(&option, args.get(index))?;
                options.min_heap = Some(kib << 10);
                index += 1;
            }
            "--gc-growth" => {
                let growth: f64 = parse_count(&option, args.get(index))?;
                if !growth.is_finite() || growth <= 0.0 {
                    return Err(format!("invalid value for {option}: {growth}"));
                }
                options.growth = Some(growth);
                index += 1;
            }
            "--compact-frag-pct" => {
                let pct: u8 = parse_count(&option, args.get(index))?;
                if pct > 100 {
                    return Err(format!("invalid value for {option}: {pct}"));
                }
                options.compact_frag_pct = Some(pct);
                index += 1;
            }
            "--stack-limit" => {
                options.stack_limit = Some(parse_count(&option, args.get(index))?);
                index += 1;
            }
            "--gc-stress" => options.gc_stress = Some(1),
            stress if stress.starts_with("--gc-stress=") => {
                let value = &stress["--gc-stress=".len()..];
                let interval = value
                    .parse()
                    .map_err(|_| format!("--gc-stress: not a count: {value}"))?;
                options.gc_stress = Some(interval);
            }
            short if short.starts_with('-') && !short.starts_with("--") => {
                for short_option in short[1..].chars() {
                    match short_option {
                        'q' => quit = true,
                        'v' => return Ok(version()),
                        'h' => {
                            println!("{USAGE}");
                            return Ok(ExitCode::SUCCESS);
                        }
                        _ => return Err(format!("unknown option: -{short_option}")),
                    }
                }
            }
            _ => return Err(format!("unknown option: {option}")),
        }
    }

    if options.gc_stress.is_some() && !cfg!(feature = "gc-stress") {
        return Err("--gc-stress needs a build with the gc-stress feature".into());
    }

    if quit {
        let mut runtime = match create_runtime(&options) {
            Ok(runtime) => runtime,
            Err(code) => return Ok(code),
        };
        configure_runtime(&mut runtime, &options);
        report_statistics(&runtime, &options);
        return Ok(ExitCode::SUCCESS);
    }

    let Some(file) = args.get(index) else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };

    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("{file}: {error}");
            return Ok(ExitCode::from(1));
        }
    };

    if !has_magic(&bytes) {
        eprintln!(
            "qjs-rt: {file}: expected a precompiled .oxc code image (compile source with `qjsc -o app.oxc {file}`)"
        );
        return Ok(ExitCode::from(1));
    }

    let script_args = args[index..].to_vec();
    let from_snapshot = options.load_snapshot.is_some();
    let mut runtime = match create_runtime(&options) {
        Ok(runtime) => runtime,
        Err(code) => return Ok(code),
    };
    configure_runtime(&mut runtime, &options);

    let install_result = if from_snapshot {
        update_script_args(&mut runtime, &script_args)
    } else {
        runtime.install_qjs_helpers(Some(&script_args))
    };
    if let Err(error) = install_result {
        report_heap_error(error);
        return Ok(ExitCode::from(1));
    }

    let script = match runtime.load_image(&bytes) {
        Ok(script) => script,
        Err(LoadError::Heap(error)) => {
            report_heap_error(error);
            report_statistics(&runtime, &options);
            return Ok(ExitCode::from(1));
        }
        Err(LoadError::Rejected(error)) => {
            eprintln!("qjs-rt: {file}: {error}");
            report_statistics(&runtime, &options);
            return Ok(ExitCode::from(1));
        }
    };

    let handle = runtime.hold(Value::object(script));
    let outcome = runtime.run_script(script);
    runtime.release(handle);

    let code = match outcome {
        Ok(value) => {
            let value_handle = runtime.hold(value);
            let drained = drain_pending_jobs(&mut runtime);
            let unhandled = report_unhandled_rejections(&mut runtime);
            let code = if !drained || unhandled {
                ExitCode::from(1)
            } else {
                if options.print_result {
                    let result = runtime.held(value_handle);
                    println!("{}", completion_text(&mut runtime, result));
                }
                ExitCode::SUCCESS
            };
            runtime.release(value_handle);
            code
        }
        Err(throw) => {
            report_exception(&mut runtime, throw.0);
            ExitCode::from(1)
        }
    };

    report_statistics(&runtime, &options);
    Ok(code)
}

fn create_runtime(options: &Options) -> Result<Runtime, ExitCode> {
    if let Some(snapshot_path) = &options.load_snapshot {
        let bytes = match std::fs::read(snapshot_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("{snapshot_path}: {error}");
                return Err(ExitCode::from(1));
            }
        };
        Runtime::from_snapshot(
            &bytes,
            Some(Box::new(CoreSystemHost::default())),
            options.runtime_options(),
        )
        .map_err(|error| {
            eprintln!("qjs-rt: {error}");
            ExitCode::from(1)
        })
    } else {
        Runtime::with_host(
            options.runtime_options(),
            Box::new(CoreSystemHost::default()),
        )
        .map_err(|error| {
            report_heap_error(error);
            ExitCode::from(1)
        })
    }
}

fn update_script_args(runtime: &mut Runtime, args: &[String]) -> Result<(), HeapError> {
    let mut cx = runtime.native_cx();
    let mark = cx.heap_mut().roots().mark();
    let result = (|| -> Result<(), HeapError> {
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            let value = cx.new_string(arg)?;
            cx.heap_mut().roots().push(value);
            values.push(value);
        }
        let array = match cx.new_array_from(&values) {
            Ok(array) => array,
            Err(_) => return Err(HeapError::OutOfMemory),
        };
        let array_val = Value::object(array);
        cx.heap_mut().roots().push(array_val);
        let key_units: Vec<u16> = "scriptArgs".encode_utf16().collect();
        let key = cx.key_from_units(&key_units)?;
        let global = cx.realm().global();
        let desc = oxide_core::PropertyDescriptor {
            value: Some(array_val),
            writable: Some(true),
            enumerable: Some(false),
            configurable: Some(true),
            get: None,
            set: None,
        };
        let _ = cx.define_own_property(global, key, &desc);
        Ok(())
    })();
    cx.heap_mut().roots().truncate(mark);
    result
}

fn configure_runtime(runtime: &mut Runtime, options: &Options) {
    runtime.set_can_block(false);
    runtime.set_track_rejections(options.dump_unhandled_rejection);
    runtime.heap_mut().gc_mut().record_pauses = options.gc_stats;
    #[cfg(feature = "gc-stress")]
    if let Some(interval) = options.gc_stress {
        let gc = runtime.heap_mut().gc_mut();
        gc.stress = interval > 0;
        gc.stress_interval = interval.max(1);
    }
}

fn drain_pending_jobs(runtime: &mut Runtime) -> bool {
    loop {
        match runtime.run_pending_job() {
            Ok(true) => {}
            Ok(false) => return true,
            Err(throw) => report_exception(runtime, throw.0),
        }
    }
}

fn report_unhandled_rejections(runtime: &mut Runtime) -> bool {
    let promises = runtime.unhandled_rejections().to_vec();
    if promises.is_empty() {
        return false;
    }
    let reasons: Vec<Value> = {
        let mut cx = runtime.native_cx();
        promises
            .iter()
            .map(|&promise| {
                cx.promise_state(promise)
                    .map_or(Value::UNDEFINED, |(_, reason)| reason)
            })
            .collect()
    };
    let handles: Vec<_> = reasons.iter().map(|&reason| runtime.hold(reason)).collect();
    runtime.clear_unhandled_rejections();

    let stderr = std::io::stderr();
    let mut stderr = stderr.lock();
    for handle in handles {
        let reason = runtime.held(handle);
        let text = runtime.print_value_bytes(reason);
        let _ = stderr.write_all(b"Possibly unhandled promise rejection: ");
        let _ = stderr.write_all(&text);
        let _ = stderr.write_all(b"\n");
        runtime.release(handle);
    }
    true
}

fn completion_text(runtime: &mut Runtime, value: Value) -> String {
    match value.kind() {
        Kind::Undefined => "undefined".to_owned(),
        Kind::Null => "null".to_owned(),
        Kind::Bool => (value == Value::TRUE).to_string(),
        Kind::Int32 => value.as_int32().unwrap_or(0).to_string(),
        Kind::Number => runtime.display(value).unwrap_or_else(|_| "NaN".to_owned()),
        Kind::BigInt => runtime
            .native_cx()
            .bigint_decimal(value)
            .unwrap_or_else(|| "0".to_owned()),
        Kind::String => runtime.native_cx().string_lossy(value).unwrap_or_default(),
        Kind::Object | Kind::Struct => "[object Object]".to_owned(),
        Kind::Symbol => "Symbol()".to_owned(),
        Kind::Empty => "undefined".to_owned(),
    }
}

fn report_heap_error(error: HeapError) {
    match error {
        HeapError::OutOfMemory => eprintln!("InternalError: out of memory"),
        other => eprintln!("qjs-rt: {other}"),
    }
}

fn report_exception(runtime: &mut Runtime, exception: Value) {
    let text = runtime.print_value_bytes(exception);
    let stderr = std::io::stderr();
    let mut stderr = stderr.lock();
    let _ = stderr.write_all(&text);
    let _ = stderr.write_all(b"\n");
}

fn report_statistics(runtime: &Runtime, options: &Options) {
    if options.ic_stats
        && let Some(report) = runtime.ic_report(10)
    {
        eprint!("{report}");
    }
    if options.gc_stats {
        let gc = runtime.heap().gc();
        let stats = gc.stats;
        let mut pauses = gc.pauses.clone();
        pauses.sort();
        let percentile = |p: usize| {
            pauses
                .get((pauses.len() * p / 100).min(pauses.len().saturating_sub(1)))
                .map_or(0.0, |pause| pause.as_secs_f64() * 1e3)
        };
        eprintln!(
            "gc: {} collections, total pause {:.1} ms, p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms, \
             live {} KiB, reserved {} KiB",
            stats.collections,
            stats.total_pause.as_secs_f64() * 1e3,
            percentile(50),
            percentile(99),
            stats.max_pause.as_secs_f64() * 1e3,
            stats.live_bytes / 1024,
            runtime.heap().bytes() / 1024,
        );
    }
    if options.memory_report {
        eprint!("{}", runtime.memory_report());
    }
}
