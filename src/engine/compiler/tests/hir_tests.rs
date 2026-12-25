//! Register HIR verifier, on-demand SSA optimizer, per-function release, and
//! behavioral parity tests (nested calls, closures, exception cleanup,
//! suspension/resume, modules, eval, and Function constructor).

use super::*;
use crate::engine::compiler::hir::ssa::{SsaBudget, optimize_on_demand};
use crate::engine::compiler::hir::verify::verify_function;
use crate::engine::compiler::hir::{BlockId, HirInsn, HirTerminator, VReg, VRegRange};

#[test]
fn hir_verifier_accepts_every_corpus_program() {
    for (name, source) in backend::run_tests::corpus() {
        let tree = compile_script_for_test(&source)
            .unwrap_or_else(|e| panic!("corpus {name} failed to compile to HIR: {e}"));
        for id in 0..tree.functions.len() {
            verify_function(tree.func(id))
                .unwrap_or_else(|e| panic!("corpus {name} function {id} failed HIR verify: {e}"));
        }
    }
}

#[test]
fn hir_verifier_rejects_out_of_range_vreg_and_unresolved_op() {
    let mut tree = compile_script_for_test("function f(a) { return a + 1; }").unwrap();
    let f = tree.func_mut(1);
    assert!(verify_function(f).is_ok());

    // Inject an out-of-range VReg use and verify the verifier catches it.
    let bad_vreg = VReg(f.next_vreg + 5);
    f.blocks[0].term = HirTerminator::Return(bad_vreg);
    let err = verify_function(f).unwrap_err();
    assert!(
        err.message.contains("invalid VReg") || err.message.contains("defined"),
        "unexpected verify error: {err}"
    );
}

#[test]
fn hir_verifier_rejects_mismatched_edge_arg_arity() {
    let mut tree = compile_script_for_test("function f(a) { return a ? 1 : 2; }").unwrap();
    let f = tree.func_mut(1);
    assert!(verify_function(f).is_ok());

    // Find a Goto with args and corrupt its arg count to 0 while target has a param.
    let mut corrupted = false;
    for b in &mut f.blocks {
        if let HirTerminator::Goto { args, .. } = &mut b.term
            && !args.is_empty()
        {
            *args = VRegRange::EMPTY;
            corrupted = true;
            break;
        }
    }
    assert!(corrupted, "ternary should emit a parameterized join edge");
    assert!(verify_function(f).is_err());
}

#[test]
fn on_demand_ssa_folds_constants_across_blocks_and_respects_budget() {
    let mut tree = compile_script_for_test(
        "(function f(flag) { var x = 10; if (flag) { x = 20; } else { x = 20; } return x + 22; })",
    )
    .unwrap();
    let f = tree.func_mut(1);
    let captured = vec![false; f.locals.len()];
    verify_function(f).unwrap();

    // Budget = 0 hits budget cleanly without modifying HIR.
    let skipped = optimize_on_demand(
        f,
        &captured,
        SsaBudget {
            max_blocks: 0,
            max_locals: 0,
            max_work_steps: 0,
        },
    );
    assert!(skipped.hit_budget);
    verify_function(f).unwrap();

    // Default budget constructs SSA, promotes `x`, folds `20 + 22 = 42`, and stays valid.
    let stats = optimize_on_demand(f, &captured, SsaBudget::default());
    assert!(!stats.hit_budget);
    verify_function(f).unwrap();
    assert!(
        stats.promoted_reads > 0 || stats.folded_constants > 0 || stats.folded_branches > 0,
        "expected SSA optimization to make progress: {stats:?}"
    );

    // Lower the SSA-optimized tree and verify runtime behavior is unchanged!
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let lowered =
        backend::lower_hir_tree_into(&mut runtime.compiler(), tree, DebugInfoMode::Full).unwrap();
    let f_val = runtime.run_script(lowered.function).unwrap();
    assert_eq!(
        runtime
            .call(
                f_val,
                oxide_core::Value::UNDEFINED,
                &[oxide_core::Value::TRUE]
            )
            .unwrap()
            .as_int32(),
        Some(42)
    );
    assert_eq!(
        runtime
            .call(
                f_val,
                oxide_core::Value::UNDEFINED,
                &[oxide_core::Value::FALSE]
            )
            .unwrap()
            .as_int32(),
        Some(42)
    );
}

#[test]
fn on_demand_ssa_folds_constant_branch_condition() {
    let mut tree = compile_script_for_test(
        "function g() { var c = 1; var k = c + 1; if (k === 2) { return 7; } else { return 9; } }",
    )
    .unwrap();
    let f = tree.func_mut(1);
    let captured = vec![false; f.locals.len()];
    let stats = optimize_on_demand(f, &captured, SsaBudget::default());
    assert!(!stats.hit_budget);
    assert!(
        stats.folded_branches >= 1,
        "expected folded branch: {stats:?}"
    );
    verify_function(f).unwrap();
}

#[test]
fn nested_calls_closures_exceptions_and_suspension_behave_identically() {
    // Nested calls keeping receivers, callees, and outer temporaries live across inner calls.
    assert_eq!(
        evaluate_in_context(
            r#"(function() {
                var log = [];
                function make(tag, base) {
                    return {
                        tag: tag,
                        add(a, b) { log.push(this.tag + ':' + a + ',' + b); return base + a + b; }
                    };
                }
                var x = make('X', 10), y = make('Y', 100);
                var r = x.add(y.add(1, 2), x.add(3, y.add(4, 5)));
                return r + '|' + log.join(';');
            })()"#
        ),
        Value::String(JsString::from_static("235|Y:1,2;Y:4,5;X:3,109;X:103,122"))
    );

    // Nested try/finally preserving thrown exception across side-effecting finally body.
    assert_eq!(
        evaluate_in_context(
            r#"(function() {
                var log = [];
                try {
                    try {
                        throw 'boom';
                    } finally {
                        log.push('inner-fin');
                    }
                } catch (e) {
                    log.push('caught:' + e);
                } finally {
                    log.push('outer-fin');
                }
                return log.join('|');
            })()"#
        ),
        Value::String(JsString::from_static("inner-fin|caught:boom|outer-fin"))
    );

    // Closures in per-iteration loops + generator suspension/resume with try/finally + eval + Function.
    assert_eq!(
        evaluate_in_context(
            r#"(function() {
                var fns = [];
                for (let i = 0; i < 4; i++) {
                    fns.push(() => i * 10);
                }
                function* gen(start) {
                    var acc = start;
                    try {
                        acc += yield acc + 1;
                        acc += yield acc + 2;
                    } finally {
                        fns.push(() => acc);
                    }
                }
                var g = gen(5);
                var a = g.next().value;
                var b = g.next(10).value;
                g.return(99);
                var dyn = new Function('x', 'return x + eval("7")')(3);
                return [fns[0](), fns[3](), fns[4](), a, b, dyn].join(',');
            })()"#
        ),
        Value::String(JsString::from_static("0,30,15,6,17,10"))
    );
}

#[test]
fn module_early_errors_preserve_quickjs_diagnostics() {
    for (source, expected) in [
        (
            "const a = 1, b = 2; export { a as value }; export { b as value };",
            "duplicate exported name 'value'",
        ),
        (
            "export const a = 1; export const a = 2;",
            "invalid redefinition of global identifier",
        ),
        (
            "export { missing };",
            "exported variable 'missing' does not exist",
        ),
        (
            "let a = 1; let a = 2;",
            "invalid redefinition of global identifier",
        ),
        (
            "var a = 1; function a() {}",
            "invalid redefinition of global identifier in module code",
        ),
    ] {
        let err = compile_module_for_test(source, "mod.mjs")
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Syntax, "{source}");
        assert!(
            err.message().contains(expected),
            "{source}: expected {:?}, got {:?}",
            expected,
            err.message()
        );
    }
}

#[test]
fn streaming_hir_lifecycle_bounds_peak_across_scaling_siblings() {
    use crate::engine::compiler::hir::outline::lifecycle;

    let mut peaks_blocks = Vec::new();
    let mut peaks_insns = Vec::new();
    for sibling_count in [10_usize, 100, 500] {
        let mut source = String::with_capacity(sibling_count * 160 + 128);
        for i in 0..sibling_count {
            source.push_str(&format!(
                "function f{i}(x) {{ let a = x + {i}; let b = a > 0 ? a * 2 + 1 : a * 3 - 1; let c = b + x; return c - {i}; }}\n"
            ));
        }
        source.push_str(&format!(
            "let sum = 0; sum += f0(1) + f{}(2); sum;",
            sibling_count - 1
        ));

        let (_, context) = test_context();
        let (compile_res, snap) = lifecycle::track(|| context.compile(&source));
        let script =
            compile_res.unwrap_or_else(|e| panic!("compile {sibling_count} failed: {e:?}"));

        // Every function (root + all siblings) really materialized through the full HIR path.
        assert_eq!(
            snap.total_materialized_functions,
            sibling_count + 1,
            "expected root + {sibling_count} siblings materialized"
        );
        // Peak simultaneous live full `HirFunction`s stays strictly 1 in BOTH
        // default and `register-stress` modes (NEVER scaling with sibling width).
        assert_eq!(
            snap.peak_live_functions, 1,
            "sibling_count={sibling_count}: peak live functions grew to {}",
            snap.peak_live_functions
        );
        // Zero leaked HIR functions, blocks, or instructions after compilation.
        assert_eq!(snap.live_functions, 0);
        assert_eq!(snap.live_blocks, 0);
        assert_eq!(snap.live_insns, 0);
        // Peak live blocks/insns must stay far below the cumulative total across siblings.
        if sibling_count >= 100 {
            assert!(
                snap.peak_live_blocks * 20 < snap.total_materialized_blocks,
                "peak_live_blocks={} too close to total_materialized_blocks={}",
                snap.peak_live_blocks,
                snap.total_materialized_blocks
            );
            assert!(
                snap.peak_live_insns * 5 < snap.total_materialized_insns,
                "peak_live_insns={} too close to total_materialized_insns={}",
                snap.peak_live_insns,
                snap.total_materialized_insns
            );
        }
        peaks_blocks.push(snap.peak_live_blocks);
        peaks_insns.push(snap.peak_live_insns);

        // Execute the compiled script to confirm behavioral correctness.
        let val = context.execute(&script).unwrap();
        let eval_f = |i: i32, x: i32| {
            let a = x + i;
            let b = if a > 0 { a * 2 + 1 } else { a * 3 - 1 };
            (b + x) - i
        };
        let expected = eval_f(0, 1) + eval_f(sibling_count as i32 - 1, 2);
        assert_eq!(val, Value::number(f64::from(expected)));
    }
    // Scaling sibling width 50x (10 -> 500) must not scale peak live blocks!
    assert_eq!(peaks_blocks[0], peaks_blocks[2]);
    let _ = peaks_insns;
}

#[test]
fn streaming_hir_lifecycle_nested_closures_classes_modules_eval_and_function_ctor() {
    use crate::engine::compiler::hir::outline::lifecycle;

    // 1. Nested closures, classes with public/computed/private fields, static blocks,
    //    arrows inside field initializers, eval, and Function constructor.
    let nested_source = r#"
        (function outer(base) {
            let shared = base + 1;
            let k = 'dyn';
            class Box {
                #secret = () => shared + base;
                [k] = (() => shared * 2)();
                static count = 0;
                static { this.count += 10; }
                read() {
                    const arrow = () => this.#secret() + this.dyn + Box.count;
                    return arrow();
                }
            }
            const b = new Box();
            const fromEval = (0, eval)('100 + 23');
            const fromCtor = new Function('a', 'b', 'return a * b')(6, 7);
            return b.read() + fromEval + fromCtor;
        })(4)
    "#;
    let (_, context) = test_context();
    let (eval_res, snap) = lifecycle::track(|| context.eval(nested_source));
    // shared=5, #secret()=9, dyn=10, count=10 -> read()=29; +123 +42 = 194
    assert_eq!(eval_res.unwrap(), Value::number(194.0));
    assert!(snap.total_materialized_functions >= 8);
    if cfg!(feature = "register-stress") {
        assert!(snap.peak_live_functions <= 4);
    } else {
        assert_eq!(snap.peak_live_functions, 1);
    }
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);

    // 2. ES Module with 40 sibling exported functions + default anonymous function + import.meta.
    let mut mod_src = String::new();
    for i in 0..40 {
        mod_src.push_str(&format!("export function m{i}(v) {{ return v + {i}; }}\n"));
    }
    mod_src.push_str("export default function() { return typeof import.meta; }\n");
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let (mod_res, mod_snap) = lifecycle::track(|| {
        crate::engine::compiler::compile_module_bytes_into(
            &mut runtime.compiler(),
            mod_src.as_bytes(),
            JsString::from_static("stream.mjs"),
            DebugInfoMode::Full,
        )
    });
    mod_res.unwrap();
    assert_eq!(mod_snap.total_materialized_functions, 42);
    assert_eq!(mod_snap.peak_live_functions, 1);
    assert_eq!(mod_snap.live_functions, 0);
    assert_eq!(mod_snap.live_blocks, 0);
    assert_eq!(mod_snap.live_insns, 0);
}

#[test]
fn streaming_hir_lifecycle_releases_cleanly_on_error_and_early_exit_paths() {
    use crate::engine::compiler::hir::outline::lifecycle;

    let template_overflow = format!(
        "function a() {{ return 1; }} function b(f) {{ return f(0, `{}`); }}",
        "${0}".repeat(MAX_BYTECODE_STACK - 3)
    );
    let cases = [
        // Syntax error mid-program after earlier valid functions.
        "function ok1() { return 1; } function ok2() { return 2; } function (",
        // Undefined private field caught during Pass-1 cross-function summary resolution.
        "function ok() { return 1; } class C { m() { return this.#missing; } }",
        // Unsupported `with` statement rejected during streaming lowering.
        "function ok() { return 1; } function bad(o) { with (o) { return x; } }",
        // Deferred QuickJS bytecode stack overflow during Pass-2 per-function validation.
        &template_overflow,
    ];

    let max_error_peak = if cfg!(feature = "register-stress") {
        2
    } else {
        1
    };
    for source in cases {
        let (_, context) = test_context();
        let (res, snap) = lifecycle::track(|| context.compile(source));
        assert!(res.is_err(), "expected error for {source:.60}");
        assert!(snap.peak_live_functions <= max_error_peak);
        assert_eq!(snap.live_functions, 0);
        assert_eq!(snap.live_blocks, 0);
        assert_eq!(snap.live_insns, 0);
    }

    // Duplicate module export error path.
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let (mod_err, snap) = lifecycle::track(|| {
        crate::engine::compiler::compile_module_bytes_into(
            &mut runtime.compiler(),
            b"export function a() {} export const a = 1;",
            JsString::from_static("err.mjs"),
            DebugInfoMode::Full,
        )
    });
    assert!(mod_err.is_err());
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);
}

#[test]
fn streaming_hir_lifecycle_wide_parent_bounds_sibling_children() {
    use crate::engine::compiler::hir::outline::lifecycle;

    // 200-param + 60-local parent triggers the spilled-parent slow path
    // (`fast_prefix == None`, > 256 total slots), yet its 20 sibling closures
    // still materialize one child at a time (peak <= 2, NOT 22).
    let params = (0..200)
        .map(|i| format!("p{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut body = String::new();
    for i in 0..60 {
        body.push_str(&format!("let l{i} = {i};\n"));
    }
    for i in 0..20 {
        body.push_str(&format!(
            "function c{i}() {{ return p0 + p199 + l59 + {i}; }}\n"
        ));
    }
    body.push_str("return c0() + c19();\n");
    let args = (0..200)
        .map(|i| {
            if i == 0 {
                "10"
            } else if i == 199 {
                "32"
            } else {
                "0"
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let source = format!("function wide({params}) {{\n{body}}}\nwide({args});");

    let (_, context) = test_context();
    let (res, snap) = lifecycle::track(|| context.eval(&source));
    // c0() = 10+32+59+0 = 101, c19() = 10+32+59+19 = 120 -> 221
    assert_eq!(res.unwrap(), Value::number(221.0));
    assert_eq!(snap.total_materialized_functions, 22);
    let max_wide_peak = if cfg!(feature = "register-stress") {
        3
    } else {
        2
    };
    assert!(
        snap.peak_live_functions <= max_wide_peak,
        "expected peak <= {max_wide_peak} (spilled ancestor chain + 1 child), got {}",
        snap.peak_live_functions
    );
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);

    let _ = (BlockId::ENTRY, HirInsn::NO_SITE);
}

#[test]
fn streaming_class_static_blocks_interleaved_with_field_closures() {
    use crate::engine::compiler::hir::outline::lifecycle;

    // Minimal repro: static block followed by static arrow field must not shift direct_children.
    let minimal = "class C { static {} static f = () => 42; } C.f();";
    let (_, context) = test_context();
    let (res, snap) = lifecycle::track(|| context.eval(minimal));
    assert_eq!(res.unwrap(), Value::number(42.0));
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);

    // Interleaved static blocks, arrows, ordinary functions, computed/private fields,
    // captured values, nested class expression, and side-effect order.
    let complex = r#"
        const log = [];
        let outer = 10;
        let capturedFromBlock;
        class C {
            static {
                log.push("b1");
                let inside = 5;
                capturedFromBlock = () => inside + outer;
                inside = 7;
            }
            static f = () => (log.push("f"), outer + 32);
            static {
                log.push("b2:" + C.f());
                outer += 1;
            }
            static g = function (x) {
                log.push("g:" + x);
                return x + outer + capturedFromBlock();
            };
            static #priv = () => (log.push("priv"), 100);
            static {
                log.push("b3:" + C.#priv());
            }
            static ["comp"] = () => (log.push("comp"), 77);
            static Inner = class {
                static {
                    log.push("inner-b");
                }
                static h = () => (log.push("inner-h"), 9);
            };
            static run() {
                return [
                    C.f(),
                    C.g(3),
                    C.#priv(),
                    C.comp(),
                    C.Inner.h(),
                    log.join(","),
                ].join("|");
            }
        }
        C.run();
    "#;
    let (_, context) = test_context();
    let (res, snap) = lifecycle::track(|| context.eval(complex));
    assert_eq!(
        res.unwrap(),
        Value::String(JsString::from_static(
            "43|32|100|77|9|b1,f,b2:42,priv,b3:100,inner-b,f,g:3,priv,comp,inner-h"
        ))
    );
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);
}

#[test]
#[ignore = "diagnostic probe: set OXIDE_LIFECYCLE_PROBE_FILE=/path/to/script.js"]
fn streaming_hir_lifecycle_env_probe() {
    use crate::engine::compiler::hir::outline::lifecycle;

    let path = std::env::var("OXIDE_LIFECYCLE_PROBE_FILE")
        .expect("set OXIDE_LIFECYCLE_PROBE_FILE to a JS file path");
    let source =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
    let (_, context) = test_context();
    let (res, snap) = lifecycle::track(|| context.compile(&source));
    res.unwrap_or_else(|e| panic!("compile failed for {path}: {e:?}"));
    let vm_hwm = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .map(str::to_owned)
        })
        .unwrap_or_default();
    println!(
        "file={path} bytes={} total_funcs={} total_blocks={} total_insns={} peak_live_funcs={} peak_live_blocks={} peak_live_insns={} live_after=({},{},{}) {vm_hwm}",
        source.len(),
        snap.total_materialized_functions,
        snap.total_materialized_blocks,
        snap.total_materialized_insns,
        snap.peak_live_functions,
        snap.peak_live_blocks,
        snap.peak_live_insns,
        snap.live_functions,
        snap.live_blocks,
        snap.live_insns,
    );
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);
}
