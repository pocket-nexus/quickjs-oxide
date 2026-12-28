use super::*;
use crate::engine::compiler::resolution::reuse_stats;

fn compile_streaming_script_checked(source: &str) -> reuse_stats::ReuseStats {
    let runtime = Runtime::new();
    runtime.set_lazy_parsing(false); // Exercise pass two for every function.
    let context = runtime.new_context().expect("create context");
    let (res, stats) = reuse_stats::track(true, || {
        context.compile_with_filename(source, "reuse_test.js")
    });
    res.unwrap_or_else(|e| panic!("compile failed for `{source}`: {e}"));
    assert_eq!(
        stats.diff_mismatches, 0,
        "resolution reuse disagreed with full resolver on `{source}`"
    );
    assert_eq!(
        stats.diff_import_meta_mismatches, 0,
        "import.meta reuse disagreed with full resolver on `{source}`"
    );
    assert_eq!(
        stats.caches_dropped, stats.caches_created,
        "not all created caches executed Drop on `{source}`"
    );
    assert_eq!(
        stats.live_caches, 0,
        "resolution reuse leaked {} live caches after compile of `{source}`",
        stats.live_caches
    );
    assert_eq!(
        stats.live_cache_bytes, 0,
        "resolution reuse cache leaked {} bytes after compile of `{source}`",
        stats.live_cache_bytes
    );
    stats
}

#[test]
fn reuse_matches_full_resolver_across_scoping_and_capture_edge_cases() {
    let cases = [
        // Own args, locals, nested blocks, shadowing, loop order != parse order
        r#"
            function f(a, b) {
                var x = a + b;
                let y = x;
                const z = 10;
                for (let i = 0; i < 4; i++) {
                    let y = i + a;
                    x += y + z + b + i;
                }
                try {
                    y = x + z;
                } catch (e) {
                    y = e ? x : z;
                } finally {
                    x = x + y;
                }
                return x + y + z;
            }
            f(1, 2);
        "#,
        // Deep capture chain (depth 6), reading and writing outer args, var, let, const
        r#"
            function outer(p0) {
                var v0 = p0 + 1;
                let l0 = p0 + 2;
                const c0 = p0 + 3;
                return function f1(p1) {
                    let l1 = v0 + l0 + c0 + p1;
                    return function f2() {
                        return function f3() {
                            return function f4() {
                                return function f5(x) {
                                    v0 = v0 + x;
                                    l0 = l0 + l1;
                                    return p0 + p1 + v0 + l0 + c0 + l1 + Math.abs(x);
                                };
                            };
                        };
                    };
                };
            }
            outer(3)(4)()()()(5);
        "#,
        // Named function expressions (sloppy & strict), captured through relays
        r#"
            var s1 = (function named(n) {
                named = 123;
                return function() { return function() { return n ? named(n - 1) : named; }; };
            })(1)()();
            var s2 = (function() {
                'use strict';
                var f = function strictNamed(k) {
                    return function() { return k ? strictNamed(k - 1) : strictNamed; };
                };
                return f(1)();
            })();
            typeof s1 === 'function' && typeof s2 === 'function';
        "#,
        // Const assignment fallback (own local, captured local, strict named fn)
        r#"
            function badConst() {
                const c = 1;
                const g = () => { c = 2; };
                if (false) { c = 3; g(); }
                return c;
            }
            function badStrictNamed() {
                'use strict';
                var f = function inner() { if (false) { inner = 1; } return inner; };
                return f();
            }
            badConst(); badStrictNamed();
        "#,
        // Delete edge cases: delete arguments (no arguments_local created), delete global, delete local
        r#"
            var gVar = 1;
            function delCases(a) {
                var loc = 2;
                return [delete arguments, delete a, delete loc, delete gVar, delete undeclaredGlobal];
            }
            delCases(1);
        "#,
        // Annex B block-scoped function declaration in sloppy mode
        r#"
            function annexB(flag) {
                if (flag) {
                    function h() { return 42; }
                }
                return typeof h;
            }
            annexB(true);
        "#,
        // Non-simple parameter initializers & default param capturing vs body var
        r#"
            var outerX = 99;
            function paramFn(a = outerX, b = () => a + 1, { c = b() } = {}) {
                var outerX = 1;
                return a + b() + c + outerX;
            }
            var namedParam = function foo(a = foo) {
                var foo = 7;
                return [typeof a, foo];
            };
            paramFn(); namedParam();
        "#,
        // Direct eval (PrepareRef / PutPreparedRef -> GlobalRef / PutRef)
        r#"
            var gx = 10;
            function withEval() {
                eval("var y = 1;");
                gx = gx + 1;
                undeclared_eval_target = 2;
                return function inner() {
                    gx = gx + 2;
                    return gx;
                };
            }
            withEval;
        "#,
        // Derived class constructors, super(), arrow capturing derived this / new.target, private fields
        r#"
            class Base { constructor(v) { this.v = v; } m() { return this.v; } }
            class Sub extends Base {
                #p = 10;
                #getP() { return this.#p; }
                get #acc() { return this.#p; }
                set #acc(x) { this.#p = x; }
                constructor(v) {
                    const init = () => { super(v); return [this.v, new.target]; };
                    init();
                    const read = () => this.#p + this.#getP() + this.#acc + super.m() + (#p in this ? 1 : 0);
                    this.#acc = 20;
                    this.sum = read();
                }
            }
            new Sub(5).sum;
        "#,
        // Large function triggering hash-table mode (> 8 unique (scope, name) pairs) and growth (> 32)
        r#"
            function wide() {
                let v0=0,v1=1,v2=2,v3=3,v4=4,v5=5,v6=6,v7=7,v8=8,v9=9,
                    v10=10,v11=11,v12=12,v13=13,v14=14,v15=15,v16=16,v17=17,v18=18,v19=19,
                    v20=20,v21=21,v22=22,v23=23,v24=24,v25=25,v26=26,v27=27,v28=28,v29=29,
                    v30=30,v31=31,v32=32,v33=33,v34=34,v35=35,v36=36,v37=37,v38=38,v39=39;
                return (v0+v1+v2+v3+v4+v5+v6+v7+v8+v9+v10+v11+v12+v13+v14+v15+v16+v17+v18+v19
                    +v20+v21+v22+v23+v24+v25+v26+v27+v28+v29+v30+v31+v32+v33+v34+v35+v36+v37+v38+v39)
                    + (v0+v1+v2+v3+v4+v5+v6+v7+v8+v9+v10+v11+v12+v13+v14+v15+v16+v17+v18+v19
                    +v20+v21+v22+v23+v24+v25+v26+v27+v28+v29+v30+v31+v32+v33+v34+v35+v36+v37+v38+v39);
            }
            wide();
        "#,
    ];

    let mut total_reused = 0u64;
    let mut total_hash_funcs = 0u64;
    for source in cases {
        let stats = compile_streaming_script_checked(source);
        total_reused += stats.pass2_ident_reused;
        total_hash_funcs += stats.functions_hash_mode;
    }
    assert!(total_reused > 100, "expected substantial Pass-2 reuse");
    assert!(
        total_hash_funcs >= 1,
        "expected wide function to exercise hash-table mode"
    );

    // Also verify runtime evaluation results on key cases.
    assert_eq!(
        evaluate_in_context(
            r#"
            (function() {
                var outerX = 99;
                function paramFn(a = outerX, b = () => a + 1, { c = b() } = {}) {
                    var outerX = 1;
                    return a + b() + c + outerX;
                }
                return paramFn();
            })()
            "#
        ),
        Value::Int(300)
    );
    assert_eq!(
        evaluate_in_context(
            r#"
            (function() {
                function outer(p0) {
                    var v0 = p0 + 1;
                    let l0 = p0 + 2;
                    const c0 = p0 + 3;
                    return function f1(p1) {
                        let l1 = v0 + l0 + c0 + p1;
                        return function f2() {
                            return function f3(x) {
                                v0 += x; l0 += l1;
                                return p0 + p1 + v0 + l0 + c0 + l1;
                            };
                        };
                    };
                }
                return outer(3)(4)()(5);
            })()
            "#
        ),
        Value::Int(65)
    );
}

#[test]
fn reuse_covers_modules_and_import_meta_and_releases_cache() {
    let compile_module_checked = |source: &str, name: &'static str| {
        let mut runtime =
            oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
        let (res, stats) = reuse_stats::track(true, || {
            compile_module_bytes_into(
                &mut runtime.compiler(),
                source.as_bytes(),
                JsString::from_static(name),
                DebugInfoMode::Full,
                false,
            )
        });
        assert!(
            res.is_ok(),
            "module `{name}` compile failed: {:?}",
            res.err()
        );
        assert_eq!(stats.diff_mismatches, 0, "ident diff mismatch in `{name}`");
        assert_eq!(
            stats.diff_import_meta_mismatches, 0,
            "import.meta diff mismatch in `{name}`"
        );
        assert_eq!(
            stats.caches_dropped, stats.caches_created,
            "unreleased caches in `{name}`"
        );
        assert_eq!(stats.live_caches, 0);
        assert_eq!(stats.live_cache_bytes, 0);
        stats
    };

    // Case C (aligned module): top-level `import.meta` before child function `bump`.
    let aligned_source = r#"
        export let counter = 1;
        export const k = 2;
        const rootMeta = import.meta;
        export const ok = rootMeta !== null;
        export function bump(d) {
            counter = counter + d + k;
            const meta1 = import.meta;
            const meta2 = import.meta;
            return () => counter + k + (meta1 === meta2 ? 1 : 0);
        }
    "#;
    let stats_aligned = compile_module_checked(aligned_source, "mod_aligned.mjs");
    assert_eq!(stats_aligned.fb_module_unaligned, 0);
    assert!(
        stats_aligned.hit_module_local > 0,
        "expected module-local hits"
    );
    assert!(
        stats_aligned.hit_capture > 0,
        "expected captured module hits"
    );
    assert!(
        stats_aligned.pass2_import_meta_reused >= 3,
        "expected import.meta reuse hits, got {}",
        stats_aligned.pass2_import_meta_reused
    );
    assert_eq!(
        stats_aligned.diff_import_meta_checked,
        stats_aligned.pass2_import_meta_reused
    );
    assert!(
        stats_aligned.pass1_import_meta_reused >= 1,
        "expected Pass-1 import.meta dedup hit"
    );

    // Case A (original order): child `bump` uses `import.meta` BEFORE top-level
    // `rootMeta = import.meta` and `export const ok`. Because `<import.meta>` is
    // finalized at the end of module parsing in both Pass 1 and Pass 2,
    // `parsed_module.bindings` aligns 1-to-1 with `tree.module`, so both the
    // module root and child `bump` reuse Pass-1 resolution with zero unaligned
    // fallbacks and zero differential mismatches.
    let original_order_source = r#"
        export let counter = 1;
        export const k = 2;
        export function bump(d) {
            counter = counter + d + k;
            const meta1 = import.meta;
            const meta2 = import.meta;
            return () => counter + k + (meta1 === meta2 ? 1 : 0);
        }
        const rootMeta = import.meta;
        export const ok = rootMeta !== null;
    "#;
    let stats_orig = compile_module_checked(original_order_source, "mod_original_order.mjs");
    assert_eq!(
        stats_orig.fb_module_unaligned, 0,
        "expected deferred <import.meta> finalization to keep module root aligned"
    );
    assert_eq!(
        stats_orig.pass2_import_meta_fallback, 0,
        "expected root and child import.meta to reuse without unaligned fallback"
    );
    assert!(
        stats_orig.hit_module_local > 0,
        "expected module-local hits on aligned module root"
    );
    assert!(
        stats_orig.hit_capture > 0,
        "expected captured module hits in child bump"
    );
    assert!(
        stats_orig.pass2_import_meta_reused >= 3,
        "expected root + child bump import.meta reuse, got {}",
        stats_orig.pass2_import_meta_reused
    );
    assert_eq!(
        stats_orig.diff_import_meta_checked,
        stats_orig.pass2_import_meta_reused
    );

    // Case B: child function uses `import.meta`, followed by plain top-level
    // module bindings (no top-level `import.meta`). Pass 2 still appends
    // `<import.meta>` at the end of `parsed_module.bindings` using Pass-1's
    // `has_import_meta`, keeping module bindings 1-to-1 aligned.
    let child_meta_then_bindings = r#"
        export function getMeta() {
            return import.meta;
        }
        export const answer = 42;
        export let sum = answer + 1;
    "#;
    let stats_child_meta =
        compile_module_checked(child_meta_then_bindings, "mod_child_meta_then_bindings.mjs");
    assert_eq!(
        stats_child_meta.fb_module_unaligned, 0,
        "expected child-only import.meta module root to stay aligned"
    );
    assert_eq!(stats_child_meta.pass2_import_meta_fallback, 0);
    assert!(
        stats_child_meta.hit_module_local > 0,
        "expected module-local reuse hits for subsequent top-level bindings"
    );
    assert!(
        stats_child_meta.pass2_import_meta_reused >= 1,
        "expected child getMeta import.meta reuse"
    );
    assert_eq!(
        stats_child_meta.diff_import_meta_checked,
        stats_child_meta.pass2_import_meta_reused
    );
}

#[test]
fn reuse_releases_cache_on_compile_error() {
    let compile_raw = |source: &str, filename: &str| {
        let mut runtime =
            oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
        reuse_stats::track(false, || {
            compile_script_bytes_into(
                &mut runtime.compiler(),
                source.as_bytes(),
                filename,
                DebugInfoMode::Full,
            )
        })
    };

    // 1. Mid-Pass-1 resolution error: function `ok_fn` populates its cache in
    //    `resolve_outline_tree`, then sibling `bad_priv` fails on undefined
    //    private field `#missing` before Pass 2 starts. Real `Drop` on
    //    `CacheLiveGuard` must release every unconsumed cache.
    let (res1, s1) = compile_raw(
        "function ok_fn(x) { return x + 1; } class C { bad_priv() { return this.#missing; } }",
        "err_pass1.js",
    );
    match res1.err().expect("expected undefined private field error") {
        CompileTreeError::Front(err) => {
            assert_eq!(err.kind(), ErrorKind::Syntax);
            assert!(
                err.message().contains("undefined private field '#missing'"),
                "unexpected Pass-1 error: {}",
                err.message()
            );
        }
        other => panic!("expected Front syntax error, got {other:?}"),
    }
    assert!(
        s1.caches_created >= 1,
        "expected at least one cache created before Pass-1 error"
    );
    assert_eq!(
        s1.caches_consumed_by_pass2, 0,
        "Pass 2 should not have started"
    );
    assert_eq!(
        s1.caches_dropped, s1.caches_created,
        "real Drop must run on all caches"
    );
    assert_eq!(s1.live_caches, 0);
    assert_eq!(s1.live_cache_bytes, 0);

    // 2. Mid-Pass-2 lowering rejection (`with` statement): Pass 1 populates caches
    //    for `a`, `b`, and root; Pass 2 lowers `a` (consuming 1 cache) and aborts
    //    on `b` while `b` and root still hold unconsumed caches.
    let (res2, s2) = compile_raw(
        "function a(x) { return x + 1; } function b(o) { with (o) { return x; } } a(1); b({});",
        "err_pass2_with.js",
    );
    match res2.err().expect("expected with statement rejection") {
        CompileTreeError::Lower(err) => {
            let msg = err.to_string();
            assert!(
                msg.contains("with statements are not supported"),
                "unexpected Pass-2 error: {msg}"
            );
        }
        other => panic!("expected Lower error for with statement, got {other:?}"),
    }
    assert!(s2.caches_created >= 3, "expected caches for a, b, and root");
    assert!(
        s2.caches_consumed_by_pass2 < s2.caches_created,
        "expected unconsumed caches at error point: consumed={} created={}",
        s2.caches_consumed_by_pass2,
        s2.caches_created
    );
    assert_eq!(
        s2.caches_dropped, s2.caches_created,
        "real Drop must release unconsumed caches"
    );
    assert_eq!(s2.live_caches, 0);
    assert_eq!(s2.live_cache_bytes, 0);

    // 3. Mid-Pass-2 `resolve_single_function_hir` error: inner function exceeds
    //    `MAX_BYTECODE_STACK` in `validate_compat_stack_limit`, while outer root
    //    still holds an unconsumed cache.
    let mut deep_call = String::from("function boom(g, x) { return g(");
    for i in 0..=MAX_BYTECODE_STACK {
        if i > 0 {
            deep_call.push(',');
        }
        deep_call.push('x');
    }
    deep_call.push_str("); } function keep(y) { return y + 1; } boom; keep(1);");
    let (res3, s3) = compile_raw(&deep_call, "err_pass2_stack.js");
    match res3.err().expect("expected stack overflow error") {
        CompileTreeError::Front(err) => {
            assert!(
                err.message().contains("stack overflow"),
                "unexpected Pass-2 validation error: {}",
                err.message()
            );
        }
        other => panic!("expected Front stack overflow error, got {other:?}"),
    }
    assert!(s3.caches_created >= 2);
    assert!(
        s3.caches_consumed_by_pass2 < s3.caches_created,
        "expected outer unconsumed cache at stack-overflow error point"
    );
    assert_eq!(s3.caches_dropped, s3.caches_created);
    assert_eq!(s3.live_caches, 0);
    assert_eq!(s3.live_cache_bytes, 0);
}

#[test]
fn reuse_preserves_streaming_peak_one_hir_function() {
    use crate::engine::compiler::hir::outline::lifecycle;

    let mut source = String::from("'use strict';\n");
    for i in 0..64 {
        source.push_str(&format!(
            "function f{i}(a, b) {{ let s = a + b; for (let k = 0; k < 3; k++) s += a + b + k; return () => s + a + b; }}\n"
        ));
    }
    let runtime = Runtime::new();
    runtime.set_lazy_parsing(false); // Exercise pass two for every function.
    let context = runtime.new_context().expect("create context");
    let ((res, reuse), life) = lifecycle::track(|| {
        reuse_stats::track(true, || {
            context.compile_with_filename(&source, "streaming_peak.js")
        })
    });
    res.expect("compile succeeds");
    assert_eq!(life.live_functions, 0);
    let max_peak = if cfg!(feature = "register-stress") {
        2
    } else {
        1
    };
    assert!(
        life.peak_live_functions >= 1 && life.peak_live_functions <= max_peak,
        "streaming peak: got {}, expected 1..={max_peak}",
        life.peak_live_functions
    );
    assert_eq!(reuse.diff_mismatches, 0);
    assert_eq!(reuse.live_cache_bytes, 0);
    assert_eq!(reuse.pass2_ident_fallback, 0);
    assert!(reuse.pass2_ident_reused > 500);
}

/// Measurement hook for quantifying resolution reuse across external corpora,
/// 37 suite sources, and deep-capture workloads.
/// Run with:
/// `OXIDE_REUSE_AUDIT_FILES=/path/to/list.txt cargo test --release --lib engine::compiler::tests::resolution_reuse::audit_external_files -- --ignored --nocapture`
#[test]
#[ignore = "measurement hook"]
fn audit_external_files() {
    let list_path = std::env::var("OXIDE_REUSE_AUDIT_FILES")
        .expect("set OXIDE_REUSE_AUDIT_FILES to newline-separated JS paths");
    let diff = std::env::var("OXIDE_REUSE_DIFF").map_or(true, |v| v != "0");
    let list = std::fs::read_to_string(&list_path).expect("read file list");
    let runtime = Runtime::new();
    runtime.set_lazy_parsing(false); // Exercise pass two for every function.
    let context = runtime.new_context().expect("create context");

    for raw in list.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let path = std::path::Path::new(line);
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or(line);
        let source =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("failed reading {line}: {e}"));
        let (res, s) = reuse_stats::track(diff, || context.compile_with_filename(&source, line));
        res.unwrap_or_else(|e| panic!("compile failed for {line}: {e}"));
        assert_eq!(
            s.diff_mismatches, 0,
            "diff mismatch in {line}: {}",
            s.diff_mismatches
        );
        assert_eq!(
            s.diff_import_meta_mismatches, 0,
            "import.meta diff mismatch in {line}: {}",
            s.diff_import_meta_mismatches
        );
        assert_eq!(
            s.caches_dropped, s.caches_created,
            "unreleased caches in {line}: dropped={} created={}",
            s.caches_dropped, s.caches_created
        );
        assert_eq!(
            s.live_caches, 0,
            "leaked live caches in {line}: {}",
            s.live_caches
        );
        assert_eq!(
            s.live_cache_bytes, 0,
            "leaked cache bytes in {line}: {}",
            s.live_cache_bytes
        );
        println!(
            "{{\"case\":\"{name}\",\"bytes\":{},\"funcs\":{},\"funcs_cached\":{},\"funcs_hash\":{},\"p1_ident_total\":{},\"p1_ident_reused\":{},\"p1_ident_full\":{},\"p1_import_meta\":{},\"p1_private\":{},\"p2_ident_total\":{},\"p2_ident_reused\":{},\"p2_ident_fallback\":{},\"p2_import_meta\":{},\"p2_private\":{},\"hit_arg\":{},\"hit_local\":{},\"hit_capture\":{},\"hit_module_local\":{},\"hit_global_decl\":{},\"hit_global\":{},\"hit_pseudo_local\":{},\"hit_pseudo_capture\":{},\"fb_annex_b\":{},\"fb_delete\":{},\"fb_param\":{},\"fb_const_write\":{},\"fb_eval_put_ref\":{},\"fb_module_unaligned\":{},\"fb_mismatch\":{},\"fb_unseen\":{},\"fb_other\":{},\"caches_created\":{},\"caches_dropped\":{},\"total_cache_bytes\":{},\"peak_cache_bytes\":{},\"total_summary_ref_bytes\":{},\"peak_summary_ref_bytes\":{},\"diff_checked\":{},\"diff_mismatches\":{},\"diff_import_meta_checked\":{},\"diff_import_meta_mismatches\":{}}}",
            source.len(),
            s.functions_total,
            s.functions_with_cache,
            s.functions_hash_mode,
            s.pass1_ident_total,
            s.pass1_ident_reused,
            s.pass1_ident_full,
            s.pass1_import_meta_total,
            s.pass1_private_total,
            s.pass2_ident_total,
            s.pass2_ident_reused,
            s.pass2_ident_fallback,
            s.pass2_import_meta_total,
            s.pass2_private_total,
            s.hit_arg,
            s.hit_local,
            s.hit_capture,
            s.hit_module_local,
            s.hit_global_decl,
            s.hit_global,
            s.hit_pseudo_local,
            s.hit_pseudo_capture,
            s.fb_annex_b,
            s.fb_delete,
            s.fb_parameter_scope,
            s.fb_const_write,
            s.fb_eval_put_ref,
            s.fb_module_unaligned,
            s.fb_cache_mismatch,
            s.fb_unseen_in_pass1,
            s.fb_other_access,
            s.caches_created,
            s.caches_dropped,
            s.total_cache_bytes,
            s.peak_live_cache_bytes,
            s.total_summary_ref_bytes,
            s.peak_summary_ref_bytes,
            s.diff_checked,
            s.diff_mismatches,
            s.diff_import_meta_checked,
            s.diff_import_meta_mismatches,
        );
    }
}
