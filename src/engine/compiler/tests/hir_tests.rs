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

        let (runtime, context) = test_context();
        runtime.set_lazy_parsing(false); // Measure all eager siblings.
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
            false,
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
            false,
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

    let (runtime, context) = test_context();
    runtime.set_lazy_parsing(false); // Measure all eager siblings.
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
fn streaming_regexp_compiles_once_and_preserves_distinct_runtime_instances() {
    use crate::engine::compiler::hir::outline::lifecycle;
    use crate::engine::compiler::parser::literals::regexp_compile_probe;

    let long_pattern = "a".repeat(160);
    let source = format!(
        r#"
        const top = /\p{{Letter}}+/gu;
        function make() {{ return /foo(\d+)/g; }}
        const arrow = (s) => /{long_pattern}/.test(s);
        class Holder {{
            re = /bar/i;
            static st = /baz/m;
            static {{ this.fromBlock = /qux/s; }}
            method() {{ return this.re.test("BAR") && Holder.st.multiline && Holder.fromBlock.dotAll; }}
        }}
        const r1 = make();
        const r2 = make();
        r1.lastIndex = 5;
        const h = new Holder();
        [
            top.test("abc"),
            r1 !== r2,
            r1.lastIndex,
            r2.lastIndex,
            arrow("{long_pattern}"),
            h.method(),
        ].join(",");
    "#
    );

    let (_, context) = test_context();
    let ((compile_res, compile_calls), snap) =
        lifecycle::track(|| regexp_compile_probe::count(|| context.compile(&source)));
    let script = compile_res.expect("script with regexps should compile");
    // 6 distinct RegExp literals across root, function, arrow, class fields & static block:
    // each compiles exactly once (Pass 1 -> Pass 2 reuse), NOT twice!
    assert_eq!(
        compile_calls, 6,
        "expected each of the 6 RegExp literals to compile once, got {compile_calls}"
    );
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);

    let val = context.execute(&script).unwrap();
    assert_eq!(
        val,
        Value::String(JsString::from_static("true,true,5,0,true,true"))
    );
}

#[test]
fn streaming_regexp_drops_compiled_program_across_unicode_property_siblings() {
    use crate::engine::compiler::hir::outline::{CachedRegExp, lifecycle};
    use crate::engine::compiler::parser::literals::regexp_compile_probe;
    use oxide_core::bytecode::image::ScriptImage;

    // 128 sibling functions each returning a 20x `\p{L}` Unicode-mode RegExp
    // (12,800 B total pattern text). Pass 1 compiles each to validate, drops
    // the expanded range tables immediately, and retains only `(pattern, flags)`.
    assert!(
        size_of::<CachedRegExp>() <= 48,
        "CachedRegExp should stay compact without CompiledRegExp payload, got {}",
        size_of::<CachedRegExp>()
    );
    let unit_pattern = "\\p{L}".repeat(20);
    assert_eq!(unit_pattern.len(), 100);
    let mut source = String::with_capacity(128 * 130 + 256);
    for i in 0..128 {
        source.push_str(&format!(
            "function r{i}() {{ return /{unit_pattern}/u; }}\n"
        ));
    }
    source.push_str(
        "globalThis.__re_out = [r0() !== r0(), r0().flags, r0().test('αβγδεζηθικλμνξοπρστυ'), r127().test('short')].join(',');\n__re_out;\n",
    );

    // 1. Verify Pass-1 outline retains only compact pattern + validated flags (12,800 B pattern text).
    let source_text = crate::source::text::SourceText::from_utf8(&source);
    let tree = crate::engine::compiler::parser::context::Parser::parse_script_outline(
        &source_text,
        JsString::from_static("unicode_siblings.js"),
    )
    .expect("Pass-1 outline should succeed");
    let mut cached_count = 0usize;
    let mut cached_pattern_units = 0usize;
    for func in tree.functions.iter().flatten() {
        if let Some(outline) = func.outline.as_deref()
            && let Some(cache) = outline.pass2_cache.borrow().as_deref()
        {
            for entry in &cache.compiled_regexps {
                assert_eq!(entry.flags.canonical_string(), "u");
                cached_count += 1;
                cached_pattern_units += entry.pattern.len();
            }
        }
    }
    assert_eq!(cached_count, 128);
    assert_eq!(cached_pattern_units, 12_800);
    drop(tree);

    // 2. Verify full streaming compile runs oxide_regexp::compile once per literal (128, not 256).
    let (_, context) = test_context();
    let ((compile_res, compile_calls), snap) =
        lifecycle::track(|| regexp_compile_probe::count(|| context.compile(&source)));
    let script = compile_res.expect("unicode sibling script should compile");
    assert_eq!(compile_calls, 128);
    assert_eq!(snap.peak_live_functions, 1);
    assert_eq!(snap.live_functions, 0);
    assert_eq!(snap.live_blocks, 0);
    assert_eq!(snap.live_insns, 0);
    assert_eq!(
        context.execute(&script).unwrap(),
        Value::String(JsString::from_static("true,u,true,false"))
    );

    // 3. Verify deterministic OXBC v6 script image round-trip.
    let image =
        crate::engine::api::image::compile_script_image(source.as_bytes(), "unicode_siblings.js")
            .expect("OXBC v6 image compile should succeed");
    assert_eq!(
        image,
        crate::engine::api::image::compile_script_image(source.as_bytes(), "unicode_siblings.js")
            .unwrap()
    );
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let loaded = ScriptImage::decode(&image)
        .unwrap()
        .instantiate(&mut runtime)
        .unwrap();
    runtime.run_script(loaded).unwrap();
    let cx = &mut runtime.native_cx();
    let global = cx.global_object();
    let key = cx.heap_mut().property_key("__re_out").unwrap();
    let val = cx
        .get(global, key, oxide_core::Value::object(global))
        .unwrap();
    assert_eq!(
        cx.heap().string_text(val.as_string().unwrap()),
        "true,u,true,false"
    );
}

#[test]
fn streaming_regexp_multi_function_flags_and_byte_cap_fallback() {
    use crate::engine::compiler::hir::outline::{MAX_CACHED_REGEXP_PATTERN_BYTES, lifecycle};
    use crate::engine::compiler::parser::literals::regexp_compile_probe;

    // 1. Multiple functions with distinct flag combinations (including unsorted source flags)
    //    compile once each and preserve canonical flag strings & distinct runtime instances.
    let multi = r#"
        function f0() { return /abc/g; }
        function f1() { return /abc/ig; }
        function f2() { return /abc/usmigd; }
        function f3() { return /[\p{ASCII}]/v; }
        function f4() { return /xyz/y; }
        [
            f0().flags,
            f1().flags,
            f2().flags,
            f3().flags,
            f4().flags,
            f2() !== f2(),
            f3().test("A"),
        ].join("|");
    "#;
    let (_, context) = test_context();
    let ((res, calls), snap) =
        lifecycle::track(|| regexp_compile_probe::count(|| context.compile(multi)));
    let script = res.expect("multi-flag script should compile");
    assert_eq!(calls, 5);
    assert_eq!(snap.live_functions, 0);
    assert_eq!(
        context.execute(&script).unwrap(),
        Value::String(JsString::from_static("g|gi|dgimsu|v|y|true|true"))
    );

    // 2. Pattern-byte cap boundary (MAX_CACHED_REGEXP_PATTERN_BYTES = 512 KiB):
    //    5 functions of 100 KiB fit (500 KiB <= 512 KiB) and compile once each;
    //    the 6th (100 KiB -> 600 KiB > 512 KiB) misses the cache and recompiles in Pass 2.
    assert_eq!(MAX_CACHED_REGEXP_PATTERN_BYTES, 512 * 1024);
    let chunk = "a".repeat(100 * 1024);
    let mut byte_cap_src = String::with_capacity(6 * (chunk.len() + 48) + 128);
    for i in 0..6 {
        byte_cap_src.push_str(&format!("function b{i}() {{ return /{chunk}/; }}\n"));
    }
    byte_cap_src.push_str("b0().source.length + ':' + b5().source.length;\n");
    let (_, context) = test_context();
    let (res, calls) = regexp_compile_probe::count(|| context.compile(&byte_cap_src));
    let script = res.expect("byte-cap script should compile");
    // 6 Pass-1 compiles + 1 Pass-2 fallback recompile for b5 = 7 total.
    assert_eq!(calls, 7);
    assert_eq!(
        context.execute(&script).unwrap(),
        Value::String(JsString::from_static("102400:102400"))
    );
}

#[test]
fn streaming_regexp_early_errors_and_cache_cap_fallback() {
    use crate::engine::compiler::hir::outline::{MAX_CACHED_REGEXPS, lifecycle};
    use crate::engine::compiler::parser::literals::regexp_compile_probe;

    // 1. Invalid RegExp syntax & flags fail in Pass 1 with exact span offsets,
    //    line/column positions, error ordering, and zero leaked HIR.
    for (src, expected_substr, expected_start, expected_end, expected_line, expected_col) in [
        (
            "function f() { return /[unterminated/; }",
            "unexpected end",
            22usize,
            40usize,
            1u32,
            23u32,
        ),
        (
            "function f() {\n  return /abc/gg;\n}",
            "invalid regular expression flags",
            24,
            31,
            2,
            10,
        ),
        (
            "const ok = /a/; const bad = /(/;",
            "expecting ')'",
            28,
            31,
            1,
            29,
        ),
    ] {
        let source_text = crate::source::text::SourceText::from_utf8(src);
        let front_err = crate::engine::compiler::parser::context::Parser::parse_script_outline(
            &source_text,
            JsString::from_static("regexp.js"),
        )
        .expect_err(&format!("expected Pass-1 syntax error for {src}"));
        assert_eq!(front_err.kind(), ErrorKind::Syntax, "{src}");
        assert!(
            front_err.message().contains(expected_substr),
            "{src}: expected {:?}, got {:?}",
            expected_substr,
            front_err.message()
        );
        let span = front_err.span().expect("expected exact error span");
        assert_eq!(span.start.byte_offset, expected_start, "{src}");
        assert_eq!(span.end.byte_offset, expected_end, "{src}");
        assert_eq!(span.start.line, expected_line, "{src}");
        assert_eq!(span.start.column, expected_col, "{src}");

        let (_, context) = test_context();
        let (res, snap) = lifecycle::track(|| context.compile(src));
        assert!(res.is_err(), "expected compile error for {src}");
        assert_eq!(snap.live_functions, 0);
        assert_eq!(snap.live_blocks, 0);
        assert_eq!(snap.live_insns, 0);
    }

    // Source-order error priority: earlier syntax error beats later bad RegExp,
    // and earlier bad RegExp beats later syntax error.
    let earlier_syntax = crate::source::text::SourceText::from_utf8("const x = ; const r = /(/;");
    let err1 = crate::engine::compiler::parser::context::Parser::parse_script_outline(
        &earlier_syntax,
        JsString::from_static("order1.js"),
    )
    .unwrap_err();
    assert_eq!(err1.span().unwrap().start.byte_offset, 10);
    assert!(
        !err1.message().contains("expecting ')'"),
        "expected earlier ';' syntax error before bad regexp, got {:?}",
        err1.message()
    );

    let earlier_regexp = crate::source::text::SourceText::from_utf8("const r = /(/; const x = ;");
    let err2 = crate::engine::compiler::parser::context::Parser::parse_script_outline(
        &earlier_regexp,
        JsString::from_static("order2.js"),
    )
    .unwrap_err();
    assert_eq!(err2.span().unwrap().start.byte_offset, 10);
    assert!(
        err2.message().contains("expecting ')'"),
        "expected earlier regexp error, got {:?}",
        err2.message()
    );

    // 2. Exceeding MAX_CACHED_REGEXPS in one function stays bounded, handles
    //    repeated misses without rescanning earlier cached entries, and
    //    recompiles only the overflow literals in Pass 2.
    let overflow = 8;
    let total = MAX_CACHED_REGEXPS + overflow;
    let mut source = String::with_capacity(total * 18 + 96);
    source.push_str("let first, last;\n");
    for i in 0..total {
        if i == 0 {
            source.push_str(&format!("first = /r{i}/;\n"));
        } else {
            source.push_str(&format!("last = /r{i}/;\n"));
        }
    }
    source.push_str(&format!(
        "first.test('r0') && last.test('r{}');\n",
        total - 1
    ));

    let (_, context) = test_context();
    let (compile_res, compile_calls) = regexp_compile_probe::count(|| context.compile(&source));
    let script = compile_res.expect("overflow regexp script should compile");
    // Pass 1 compiles all `total`, caches first MAX_CACHED_REGEXPS; Pass 2 recompiles only `overflow`.
    assert_eq!(
        compile_calls,
        total + overflow,
        "expected total + overflow compiles, got {compile_calls}"
    );
    assert_eq!(context.execute(&script).unwrap(), Value::Bool(true));
}

#[test]
fn streaming_light_summary_preserves_nested_calls_arrays_labels_loops_and_params() {
    let source = r#"
        function run() {
            const log = [];
            // Nested method calls, plain calls, new, and real `...` spread calls
            // (with fixed prefix AND trailing args) sharing `call_args_scratch`.
            class Pair {
                constructor(a, b) { this.sum = a + b; }
            }
            class SpreadBox {
                constructor(...items) {
                    this.total = 0;
                    for (const x of items) this.total += x;
                }
            }
            class SubPair extends Pair {
                constructor(...xs) {
                    super(xs[0] + 1, xs[1] + 2);
                }
                val() { return super.constructor.name + ":" + this.sum; }
            }
            class SubSpread extends SpreadBox {
                constructor(xs) {
                    super(1, ...xs, 4);
                }
            }
            const obj = {
                if: 7,
                mul(a, b) { return a * b; },
                add(a, b, c) { return a + b + c; },
                sum(...nums) {
                    let s = this.if;
                    for (const n of nums) s += n;
                    return s;
                },
            };
            const sp = new SubPair(10, 20);
            const callRes = obj.add(
                obj.mul(2, 3),
                new Pair(4, 5).sum,
                obj.if + sp.sum
            );
            const spreadRes = obj.sum(
                1,
                obj.mul(2, 3),
                ...[10, 20],
                new Pair(4, 5).sum,
                ...[30]
            );
            const ctorSpread = new SpreadBox(1, ...[2, 3], 4).total + new SubSpread([20, 30]).total;
            log.push(callRes);
            log.push(spreadRes + "/" + ctorSpread);
            log.push(sp.val());

            // Dense (>32) and sparse array literals.
            const big = [
                0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,
                16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,
                32,33,,
            ];
            log.push(big.length + ":" + big[33] + ":" + (34 in big));

            // Labeled statements with comments, newlines, and non-ASCII whitespace before `:`.
            let breaks = 0;
            outer /* comment */ : for (let i = 0; i < 3; i++) {
                inner
                : for (const v of [10, 20]) {
                    if (v === 20) { breaks++; break outer; }
                }
            }
            lbl : { breaks += 10; break lbl; breaks += 100; }
            log.push(breaks);

            // Parenthesized arrows, destructuring assignment vs object/array literals, and default params.
            const f1 = (a = 3, { b } = { b: 4 }) => {
                var a = 9;
                return a + b;
            };
            const f2 = function (x = 5, y = () => x) {
                var x = 99;
                return y() + x;
            };
            let da, db, dx, dy;
            ({ a: da, b: db } = { a: 1, b: 2 });
            ([dx, dy] = [3, 4]);
            const plainObj = { a: 10, b: 20 };
            const plainArr = [30, 40];
            const parenArrow = ((z) => z * 2)(6);
            log.push([f1(), f2(), da + db + dx + dy, plainObj.a + plainArr[1], parenArrow].join("/"));
            return log.join("|");
        }
        run();
    "#;

    let (_, context) = test_context();
    let val = context.eval(source).unwrap();
    // callRes = 6 + 9 + (7 + 33) = 55
    // spreadRes = 7 + (1 + 6 + 10 + 20 + 9 + 30) = 83; ctorSpread = (1+2+3+4) + (1+20+30+4) = 65
    // sp.val() = "Pair:33"
    // big = length 35, big[33] = 33, 34 in big = false
    // breaks = 1 + 10 = 11
    // f1() = 13, f2() = 5 + 99 = 104, da+db+dx+dy = 10, plainObj.a+plainArr[1] = 50, parenArrow = 12
    assert_eq!(
        val,
        Value::String(JsString::from_static(
            "55|83/65|Pair:33|35:33:false|11|13/104/10/50/12"
        ))
    );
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

#[test]
fn streaming_module_child_import_meta_keeps_bindings_aligned_and_releases_hir() {
    use crate::engine::compiler::hir::outline::lifecycle;
    use crate::engine::compiler::module::{IrModule, IrModuleBinding};
    use crate::engine::compiler::names::NameId;
    use crate::engine::compiler::resolution::module_bindings_aligned;

    for (name, source) in [
        (
            "case_a.mjs",
            concat!(
                "export let counter = 1;\n",
                "export const k = 2;\n",
                "export function bump(d) {\n",
                "  counter = counter + d + k;\n",
                "  const m1 = import.meta;\n",
                "  const m2 = import.meta;\n",
                "  return () => counter + k + (m1 === m2 ? 1 : 0);\n",
                "}\n",
                "const rootMeta = import.meta;\n",
                "export const ok = rootMeta !== null;\n",
            ),
        ),
        (
            "case_b.mjs",
            concat!(
                "export function getMeta() { return import.meta; }\n",
                "export const answer = 42;\n",
                "export let sum = answer + 1;\n",
            ),
        ),
    ] {
        let mut runtime =
            oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
        let (res, snap) = lifecycle::track(|| {
            crate::engine::compiler::compile_module_bytes_into(
                &mut runtime.compiler(),
                source.as_bytes(),
                JsString::from_static(name),
                crate::engine::compiler::hir::DebugInfoMode::Full,
                false,
            )
        });
        assert!(
            res.is_ok(),
            "module `{name}` compile failed: {:?}",
            res.err()
        );
        let max_peak = if cfg!(feature = "register-stress") && name == "case_a.mjs" {
            2
        } else {
            1
        };
        assert!(
            snap.peak_live_functions >= 1 && snap.peak_live_functions <= max_peak,
            "streaming peak in `{name}`: got {}, expected 1..={max_peak}",
            snap.peak_live_functions
        );
        assert_eq!(snap.live_functions, 0);
        assert_eq!(snap.live_blocks, 0);
        assert_eq!(snap.live_insns, 0);
    }

    // Verify the conservative `module_bindings_aligned` guard still detects
    // synthetic binding-order divergence.
    let mut names = crate::engine::compiler::names::NameTable::new();
    let n_meta = names.intern("<import.meta>");
    let n_var = names.intern("x");
    let make_binding = |name: NameId, is_import_meta: bool| IrModuleBinding {
        name,
        declaration: None,
        declaration_scope: None,
        import: None,
        is_import_meta,
        closure_index: None,
    };
    let mut a = IrModule::default();
    a.bindings.push(make_binding(n_meta, true));
    a.bindings.push(make_binding(n_var, false));
    let mut b = IrModule::default();
    b.bindings.push(make_binding(n_var, false));
    b.bindings.push(make_binding(n_meta, true));
    assert!(!module_bindings_aligned(&a, &b));
    assert!(module_bindings_aligned(&a, &a));
}
