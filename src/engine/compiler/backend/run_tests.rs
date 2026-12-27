//! Compile scripts through register HIR and exercise the core interpreter.

use std::collections::HashSet;
use std::path::Path;

use oxide_core::Runtime;
use oxide_core::bytecode::Opcode;
use oxide_core::heap::gc::HeapLimits;

use super::lower_script;

/// Runs `source` on the core with `print` captured; an uncaught
/// exception appends `uncaught: <ToString>`.
pub(crate) fn run_on_core(source: &str) -> String {
    run_with(source, |_| {}).0
}

/// [`run_on_core`] on a runtime `setup` adjusted first; also returns the
/// number of collections the run took.
fn run_with(source: &str, setup: impl FnOnce(&mut Runtime)) -> (String, u64) {
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    setup(&mut runtime);
    // `eval` and the `Function` constructors compile through the API's host.
    runtime.set_compiler(crate::engine::api::core::compile::compile_for_core);
    runtime.install_print().unwrap();
    runtime.capture_output();
    let lowered = lower_script(&mut runtime, source).unwrap_or_else(|error| panic!("{error}"));
    let handle = runtime.hold(oxide_core::Value::object(lowered.function));
    let mut result = runtime.run_script(lowered.function);
    runtime.release(handle);
    if result.is_ok() {
        result = runtime.run_jobs().map(|()| oxide_core::Value::UNDEFINED);
    }
    let mut output = runtime.take_output();
    if let Err(thrown) = result {
        let handle = runtime.hold(thrown.0);
        let text = runtime
            .display(thrown.0)
            .unwrap_or_else(|_| "<unprintable>".into());
        runtime.release(handle);
        output.push_str(&format!("uncaught: {text}\n"));
    }
    (output, runtime.heap().gc().stats.collections)
}

#[test]
fn back_edge_increments_commit_once_before_the_next_test() {
    let source = r#"
        function count(n, limit) {
            let end = limit;
            while (n < end) { n++; }
            return n;
        }
        var calls = 0;
        let obj = { valueOf() { calls++; return 4; } };
        print(count(2147483647, 2147483648), count(-0, 2), count("2", 4));
        print(count(obj, 6), calls, count(2n, 4n) === 4n);
        try {
            count({ valueOf() { if (++calls === 4) throw 42; return 4; } }, 6);
        } catch (e) { print(e, calls); }
    "#;
    assert_eq!(run_on_core(source), "2147483648 2 4\n6 2 true\n42 4\n");
}

#[test]
fn integer_masks_preserve_overflow_coercions_and_tdz_errors() {
    let source = r#"
        function add(x, y) { return (x + y) | 0; }
        function sub(x) { return (x - 1) | 4; }
        print(add(2, 3), add(2147483647, 1), sub(-2147483648), sub(1));
        print(add("1", 2), add(-0, -0), add(Infinity, 0), add(NaN, 1));
        var order = "";
        function arg(mark, value) {
            return { valueOf() { order += mark; return value; } };
        }
        try { add(arg("a", 1n), arg("b", 2n)); }
        catch (e) { print(e instanceof TypeError, order); }
        function lexical(early) { if (early) return n; let n = 7; return n; }
        try { lexical(true); } catch (e) { print(e instanceof ReferenceError); }
        print(lexical(false), add(3, 4));
    "#;
    assert_eq!(
        run_on_core(source),
        "5 -2147483648 2147483647 4\n12 0 0 0\ntrue ab\ntrue\n7 7\n"
    );
}

#[test]
fn dependent_arithmetic_keeps_signed_zero_and_coercion_order() {
    let source = r#"
        function chain(a,b,c,d,e) { return (d + c * (a + b)) * e; }
        print(chain(2147483647, 1, 2, 1, 3), 1 / chain(-0, -0, 2, -0, 3));
        print(chain(0.5, 0.5, Infinity, -Infinity, 1), chain(1, 2, 3, 4, 5));
        var log = "";
        function arg(k, v) { return { valueOf() { log += k; return v; } }; }
        print(chain(1.25, 0.25, arg("c", 2), arg("d", 1), arg("e", 5)), log);
        print(chain(1.5, 0, 2, arg("D", "4"), 2), log);
        try { chain(1.5, 0, 2, 1, arg("E", Symbol())); }
        catch (err) { print(err instanceof TypeError, log); }
        print(chain(1.5, 0, 2, 1, 5));
    "#;
    assert_eq!(
        run_on_core(source),
        "12884901891 -Infinity\nNaN 65\n20 cde\n86 cdeD\ntrue cdeDE\n20\n"
    );
}

#[test]
fn smoke() {
    assert_eq!(run_on_core("print(1 + 2)"), "3\n");
    assert_eq!(
        run_on_core("function f(a, b) { return a * b + 1; } print(f(6, 7), 'x')"),
        "43 x\n"
    );
}

/// The corpus's programs with the output each must print (`NAME.out` beside
/// `NAME.js`); `builtins_number` prints the fewest digits of a power of two,
/// as the specification says (QUICKJS-SPEC-036).
pub(crate) fn corpus() -> Vec<(String, String)> {
    corpus_with_outputs()
        .into_iter()
        .map(|(name, source, _)| (name, source))
        .collect()
}

fn corpus_with_outputs() -> Vec<(String, String, String)> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("core/tests/corpus");
    let mut files: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "js"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            let output = std::fs::read_to_string(path.with_extension("out")).unwrap();
            (name, std::fs::read_to_string(&path).unwrap(), output)
        })
        .collect()
}

/// Every corpus program prints its recorded output.
#[test]
fn corpus_prints_its_recorded_outputs() {
    let mut failures = Vec::new();
    for (name, source, expected) in corpus_with_outputs() {
        let actual = run_on_core(&source);
        if expected != actual {
            failures.push(format!(
                "==== {name}\n-- expected\n{expected}-- actual\n{actual}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A collection with 200 frames live keeps every frame's registers: each
/// frame checks its own object, string and closure after the innermost one
/// has allocated enough to collect many times.
#[test]
fn collection_under_200_frames_preserves_registers() {
    // Under the stress collector every allocation collects already.
    let iterations = if cfg!(feature = "gc-stress") {
        3
    } else {
        80000
    };
    let source = "function deep(n) { \
                    var o = { v: n }, s = 'k' + n, f = () => n * 2, a = [n, o]; \
                    if (n > 0) { \
                      var r = deep(n - 1); \
                      if (o.v !== n || s !== 'k' + n || f() !== n * 2 || a[1] !== o) \
                        throw new Error('frame ' + n + ' lost a register'); \
                      return r + 1; \
                    } \
                    var junk = []; \
                    for (var i = 0; i < ITERATIONS; i++) junk = [junk, { i: i }, 'x' + i]; \
                    return 0; \
                  } \
                  print(deep(200));"
        .replace("ITERATIONS", &iterations.to_string());
    let (output, collections) = run_with(&source, |runtime| {
        let gc = runtime.heap_mut().gc_mut();
        gc.min_heap = 64 << 10;
        // `junk` stays live, so the trigger grows with it; a small factor
        // keeps collections frequent above the startup heap.
        gc.growth_factor = 1.25;
        runtime.heap_mut().collect();
    });
    assert_eq!(output, "200\n");
    assert!(collections > 5, "only {collections} collections");
    assert!(runtime_depth_after_run_is_zero());
}

fn runtime_depth_after_run_is_zero() -> bool {
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let lowered = lower_script(&mut runtime, "function f() { return 1; } f();").unwrap();
    runtime.run_script(lowered.function).unwrap();
    runtime.vm_stack().depth() == 0
}

#[cfg(feature = "gc-stress")]
#[test]
fn stress_mode_collects_at_every_allocation() {
    let (output, collections) = run_with("var o = {}; o.a = [1, 2]; print('x' + o.a);", |_| {});
    assert_eq!(output, "x1,2\n");
    assert!(collections >= 4, "only {collections} collections");
}

/// What each fixed probe (`docs/performance/probes/fixed`) prints with
/// `print(work(37…`.
const FIXED_PROBE_OUTPUTS: &[(&str, &str)] = &[
    ("argument_move", "36\n"),
    ("array_read", "91\n"),
    ("array_write", "138\n"),
    ("bigint_256", "true\n"),
    ("bigint_32", "true\n"),
    ("bigint_64", "true\n"),
    ("call0", "37\n"),
    ("empty_loop", "37\n"),
    ("local_move", "72\n"),
    ("local_read", "41\n"),
    ("local_read_with_setup", "41\n"),
    ("number_owner_fallback", "37\n"),
    ("numeric_coercion_loop", "37\n"),
    ("numeric_local_loop", "37\n"),
    ("object_move", "2\n"),
    ("prop_read", "111\n"),
    ("prop_write", "36\n"),
    ("string_bridge", "37\n"),
    ("tdz", "37\n"),
    ("type_error", "37\n"),
];

/// The fixed probes, at a smoke-test iteration count, print their recorded
/// outputs.
#[test]
fn fixed_probes_print_their_recorded_outputs() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/performance/probes/fixed");
    let mut failures = Vec::new();
    let mut seen = 0;
    for entry in std::fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "js") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        // `print(work(N` with a small N.
        let call = source.rfind("print(work(").expect("a work call") + "print(work(".len();
        let end = call + source[call..].find([',', ')']).unwrap();
        let source = format!("{}37{}", &source[..call], &source[end..]);
        let name = path.file_stem().unwrap().to_string_lossy();
        let expected = FIXED_PROBE_OUTPUTS
            .iter()
            .find(|(probe, _)| *probe == name)
            .unwrap_or_else(|| panic!("{name} has no recorded output"))
            .1;
        seen += 1;
        let actual = run_on_core(&source);
        if expected != actual {
            failures.push(format!("{}: {expected:?} != {actual:?}", path.display()));
        }
    }
    assert_eq!(seen, FIXED_PROBE_OUTPUTS.len());
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Hand-built units can request tail returns. Register HIR emits ordinary calls.
const NOT_EMITTED: &[Opcode] = &[
    Opcode::TailCall,
    Opcode::TailCallMethod,
    // Spilled temporaries force pairwise Add instead of ConcatN. Swap remains
    // reachable through multi-parameter edge moves such as `(o.x?.m)()`.
    #[cfg(feature = "register-stress")]
    Opcode::ConcatN,
];

fn collect_opcodes(source: &str, seen: &mut HashSet<Opcode>) {
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let lowered = lower_script(&mut runtime, source).unwrap();
    for unit in runtime.code().tree(lowered.root) {
        seen.extend(runtime.code().get(unit).code.iter().map(|insn| insn.op));
    }
}

/// Check emission in both directions. An exemption must also fail the test
/// as soon as the backend starts emitting that instruction.
#[test]
fn corpus_covers_every_emitted_opcode() {
    let mut seen = HashSet::new();
    for (_, source) in corpus() {
        collect_opcodes(&source, &mut seen);
    }
    // Compile the nested function without invoking import() or requiring a module host.
    collect_opcodes(r#"function load() { return import("x"); }"#, &mut seen);
    let missing: HashSet<_> = Opcode::ALL
        .iter()
        .copied()
        .filter(|op| !seen.contains(op))
        .collect();
    assert_eq!(missing, NOT_EMITTED.iter().copied().collect());
}

#[test]
fn optional_access_and_global_references_across_eval() {
    let source = r#"
        var count = 1;
        function update(obj) {
            eval("");
            count = count + (obj?.step ?? 1);
            return count;
        }
        print(update(null), update({step: 0}), update({step: 3}), update({}));
    "#;
    let mut seen = HashSet::new();
    collect_opcodes(source, &mut seen);
    for op in [
        Opcode::JUndefinedOrNull,
        Opcode::GlobalRef,
        Opcode::GetGlobal,
        Opcode::PutRef,
    ] {
        assert!(seen.contains(&op), "missing {op:?} in {seen:?}");
    }
    assert_eq!(run_on_core(source), "2 2 5 6\n");
}

/// Measurement hook for `scripts/benchmark/bench.py slopes instructions`:
/// runs the file `PROBE_FILE` and prints its output. Ignored in ordinary runs.
#[test]
#[ignore = "measurement hook"]
fn run_probe_file() {
    let path = std::env::var("PROBE_FILE").expect("PROBE_FILE");
    let source = std::fs::read_to_string(path).unwrap();
    print!("{}", run_on_core(&source));
}

/// Development hook: prints the lowered register code of every function of the
/// script in `DUMP_SOURCE`. Ignored in ordinary runs.
#[test]
#[ignore = "development hook"]
fn dump_hir_disassembly() {
    let source = std::env::var("DUMP_SOURCE").expect("DUMP_SOURCE");
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let lowered = lower_script(&mut runtime, &source).unwrap();
    for unit in runtime.code().tree(lowered.root) {
        println!("{}", runtime.disassemble(unit));
    }
}
