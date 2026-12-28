//! Phase probe for bench.py compile lazy. One process per case and policy.
//! Only the candidate can export work counters and switch off lazy parsing.
use quickjs_oxide::engine::api::core::{Runtime, Value};
use quickjs_oxide_host::SystemHost;
use std::{env, fs, time::Instant};

#[cfg(feature = "test-support")]
fn counters() -> String {
    let w = quickjs_oxide::engine::api::core::parse_work();
    format!(
        "{} {} {} {} {} {} {}",
        w.preparsed,
        w.preparsed_bytes,
        w.full,
        w.full_bytes,
        w.generated,
        w.instruction_bytes,
        w.retained_source
    )
}
#[cfg(not(feature = "test-support"))]
fn counters() -> String {
    "- - - - - - -".into()
}

fn record(runtime: &Runtime, phase: &str, ns: u128) {
    let m = runtime.memory_report().expect("memory report");
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kib = |label: &str| {
        status
            .lines()
            .find_map(|s| s.strip_prefix(label))
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or("-")
    };
    println!(
        "{phase} {ns} {} {} {} {} {} {}",
        counters(),
        m.reserved_bytes(),
        m.code.source_bytes,
        m.code.instruction_bytes,
        kib("VmRSS:"),
        kib("VmHWM:")
    );
}

fn main() {
    let args: Vec<_> = env::args().collect();
    if args[1] == "--version" {
        println!(
            "oxide-lazy-probe 1 {}",
            if cfg!(feature = "test-support") {
                "counters"
            } else {
                "plain"
            }
        );
        return;
    }
    let source = fs::read_to_string(&args[2]).expect("source");
    let calls = fs::read_to_string(&args[3]).expect("driver");
    let expected = Value::Int(args[4].parse().unwrap());
    let repeats: u32 = args[5].parse().unwrap();
    let runtime = Runtime::new_with_host_services(SystemHost::default());
    #[cfg(feature = "test-support")]
    runtime.set_lazy_parsing(match args[1].as_str() {
        "eager" => false,
        "lazy" => true,
        _ => panic!("expected eager or lazy"),
    });
    #[cfg(not(feature = "test-support"))]
    assert_eq!(args[1], "base");
    let context = runtime.new_context().expect("context");
    let driver = context
        .compile_with_filename(&calls, "driver.js")
        .expect("driver");
    let start = Instant::now();
    let script = context
        .compile_with_filename(&source, "source.js")
        .expect("compile");
    let ns = start.elapsed().as_nanos();
    drop(source);
    record(&runtime, "compile", ns);
    let start = Instant::now();
    context.execute(&script).expect("load");
    record(&runtime, "load", start.elapsed().as_nanos());
    let start = Instant::now();
    let value = context.execute(&driver).expect("first");
    let ns = start.elapsed().as_nanos();
    assert_eq!(value, expected);
    record(&runtime, "first", ns);
    let start = Instant::now();
    for _ in 0..repeats {
        assert_eq!(context.execute(&driver).expect("repeat"), expected);
    }
    record(&runtime, "repeat", start.elapsed().as_nanos());
    drop((script, driver));
    if args[6] == "retain" {
        context
            .eval("var survivor = fs[fs.length-1]; fs = null;")
            .expect("retain one");
        runtime.run_gc().expect("collect siblings");
        record(&runtime, "survivor", 0);
        context.eval("survivor = null;").expect("release");
    } else {
        context.eval("tearDownCodeLoad()").expect("teardown");
    }
    runtime.run_gc().expect("collect");
    record(&runtime, "gc", 0);
}
