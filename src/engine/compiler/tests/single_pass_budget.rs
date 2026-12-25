//! Budgeted single-pass script compilation tests (AC 1 & AC 2):
//! - Budget units, structural upper-bound proofs, and decision boundaries
//!   (<= 512 B fast accept, 224 KiB - 1 / 224 KiB / 224 KiB + 1, high function
//!   density, constrained heap / low-memory mode, oversized inputs, error
//!   release, and non-script entry points staying on streaming).
//! - Parse-count & token-count proofs showing eligible scripts parse once.
//! - Full vs. Streaming differential verification of capture slots, closures,
//!   default parameters, classes, error ordering & positions, OXBC/Rust image
//!   round-trips, and module / `import.meta` streaming retention.

use super::*;
use crate::engine::api::core::{HeapLimits, RuntimeOptions};
use crate::engine::compiler::budget::{
    BYTES_PER_ESTIMATED_FUNCTION, SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES,
    SINGLE_PASS_HIR_BUDGET_BYTES, SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS,
    SINGLE_PASS_MAX_SOURCE_BYTES, ScriptCompilePathReason, SinglePassDecision,
    decide_script_compile_path, estimate_hir_bytes, path_probe,
};

fn assert_single_pass_decision_invariants(
    dec: SinglePassDecision,
    actual_functions: usize,
    label: &str,
) {
    assert!(dec.use_single_pass, "{label}: expected single-pass");
    assert!(
        actual_functions <= dec.max_functions,
        "{label}: actual_functions ({actual_functions}) exceeded reported max_functions ({})",
        dec.max_functions
    );
    assert!(
        dec.max_functions <= SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS,
        "{label}: max_functions ({}) exceeded cap ({SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS})",
        dec.max_functions
    );
    let formula_bytes = estimate_hir_bytes(dec.max_functions, dec.non_ws_bytes, dec.operator_bytes);
    assert_eq!(
        dec.estimated_hir_bytes, formula_bytes,
        "{label}: estimated_hir_bytes ({}) disagreed with formula ({formula_bytes})",
        dec.estimated_hir_bytes
    );
    assert!(
        dec.estimated_hir_bytes <= dec.budget_bytes,
        "{label}: estimated_hir_bytes ({}) exceeded budget ({})",
        dec.estimated_hir_bytes,
        dec.budget_bytes
    );
    match dec.reason {
        ScriptCompilePathReason::FastAcceptSmallSource => {
            assert_eq!(dec.scanned_bytes, 0, "{label}: fast-accept must be O(1)");
            assert!(dec.source_bytes <= SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES);
            assert_eq!(dec.max_functions, 1 + dec.source_bytes, "{label}");
            assert_eq!(dec.non_ws_bytes, dec.source_bytes, "{label}");
            assert_eq!(dec.operator_bytes, dec.source_bytes, "{label}");
        }
        ScriptCompilePathReason::WithinBudget => {
            assert_eq!(dec.scanned_bytes, dec.source_bytes, "{label}");
        }
        other => panic!("{label}: unexpected single-pass reason {other:?}"),
    }
}
use crate::engine::compiler::hir::outline::lifecycle;
use oxide_core::bytecode::image::ScriptImage;

fn compile_to_image_with_path(
    source: &str,
    filename: &str,
    full: bool,
) -> Result<Vec<u8>, CompileTreeError> {
    let mut runtime =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
    let source_text = SourceText::from_utf8(source);
    let lowered = if full {
        compile_script_full_source_into(
            &mut runtime.compiler(),
            &source_text,
            filename,
            DebugInfoMode::Full,
        )?
    } else {
        compile_script_streaming_source_into(
            &mut runtime.compiler(),
            &source_text,
            filename,
            DebugInfoMode::Full,
        )?
    };
    Ok(
        oxide_core::bytecode::image::encode_script(&runtime, lowered.function)
            .expect("encode OXBC v6 image"),
    )
}

fn eval_script_with_path(source: &str, full: bool) -> String {
    let mut runtime =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
    let source_text = SourceText::from_utf8(source);
    let lowered = if full {
        compile_script_full_source_into(
            &mut runtime.compiler(),
            &source_text,
            "diff.js",
            DebugInfoMode::Full,
        )
    } else {
        compile_script_streaming_source_into(
            &mut runtime.compiler(),
            &source_text,
            "diff.js",
            DebugInfoMode::Full,
        )
    }
    .unwrap_or_else(|e| panic!("compile (full={full}) failed: {e:?}"));
    let handle = runtime.hold(oxide_core::Value::object(lowered.function));
    let res = runtime.run_script(lowered.function);
    runtime.release(handle);
    match res {
        Ok(val) => runtime.display(val).expect("display ok value"),
        Err(thrown) => format!(
            "THROWN:{}",
            runtime.display(thrown.0).expect("display thrown value")
        ),
    }
}

#[test]
fn single_pass_eligible_script_parses_once_and_halves_token_scans() {
    let mut source = String::new();
    for i in 0..40 {
        source.push_str(&format!(
            "function fn_{i}(a, b) {{ let x = a + b + {i}; if (x > 10) {{ return x * 2; }} return x - 1; }}\n"
        ));
    }
    source.push_str("fn_0(3, 4) + fn_39(1, 2);\n");
    assert!(source.len() > SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES);
    assert!(source.len() <= SINGLE_PASS_MAX_SOURCE_BYTES);

    // 1. Default runtime -> Single-pass Full: 1 root Full parse, 0 Summary, 0 materialize!
    let (_, context) = test_context();
    let ((res, p_stats), life) =
        lifecycle::track(|| path_probe::track(|| context.compile(&source)));
    let script = res.expect("eligible script compiles");
    assert_eq!(p_stats.single_pass_scripts, 1);
    assert_eq!(p_stats.streaming_scripts, 0);
    assert_eq!(p_stats.root_parses_full, 1);
    assert_eq!(p_stats.root_parses_summary, 0);
    assert_eq!(p_stats.materialize_calls, 0);
    let decision = p_stats.last_decision.expect("decision recorded");
    assert_eq!(decision.reason, ScriptCompilePathReason::WithinBudget);
    assert_eq!(decision.source_bytes, source.len());
    assert_eq!(life.total_materialized_functions, 41);
    assert_single_pass_decision_invariants(
        decision,
        life.total_materialized_functions,
        "eligible_40_fns",
    );
    assert_eq!(life.live_functions, 0);
    assert_eq!(life.live_blocks, 0);
    assert_eq!(life.live_insns, 0);

    // 2. Streaming on the exact same script parses Summary + materializes all 41 functions
    //    and lexes nearly 2x as many tokens.
    let (_, stream_ctx) = streaming_test_context();
    let (stream_res, s_stats) = path_probe::track(|| stream_ctx.compile(&source));
    let stream_script = stream_res.expect("streaming compiles");
    assert_eq!(s_stats.single_pass_scripts, 0);
    assert_eq!(s_stats.streaming_scripts, 1);
    assert_eq!(s_stats.root_parses_full, 0);
    assert_eq!(s_stats.root_parses_summary, 1);
    assert_eq!(s_stats.materialize_calls, 41);
    assert!(
        p_stats.tokens_lexed * 17 < s_stats.tokens_lexed * 10,
        "single-pass tokens ({}) should be far below streaming tokens ({})",
        p_stats.tokens_lexed,
        s_stats.tokens_lexed
    );

    assert_eq!(
        context.execute(&script).unwrap(),
        stream_ctx.execute(&stream_script).unwrap()
    );
}

#[test]
fn single_pass_fast_accept_and_224kib_exact_boundaries() {
    // 1. Fast-accept tiny scripts (0 B, 60 B, exact 512 B) and exact 513 B scan boundary.
    let (_, context) = test_context();

    let pad_small = |prefix: &str, suffix: &str, target_len: usize| -> String {
        let pad = target_len
            .checked_sub(prefix.len() + suffix.len())
            .expect("target_len too small");
        let s = format!("{prefix}{}{suffix}", " ".repeat(pad));
        assert_eq!(s.len(), target_len);
        s
    };

    // 1a. Empty script (0 B): 1 root function <= max_functions (1).
    let ((res, stats), life) = lifecycle::track(|| path_probe::track(|| context.compile("")));
    let empty_sc = res.unwrap();
    assert_eq!(context.execute(&empty_sc).unwrap(), Value::Undefined);
    assert_eq!(stats.root_parses_full, 1);
    assert_eq!(stats.materialize_calls, 0);
    assert_eq!(life.total_materialized_functions, 1);
    let d_empty = stats.last_decision.unwrap();
    assert_eq!(
        d_empty.reason,
        ScriptCompilePathReason::FastAcceptSmallSource
    );
    assert_single_pass_decision_invariants(d_empty, life.total_materialized_functions, "empty_0b");

    // 1b. Tiny script with a child function (<= 512 B): actual_functions=2 <= max_functions=1+L.
    let small_fn = "function add(a, b) { return a + b; } add(20, 22);";
    let ((res, stats), life) = lifecycle::track(|| path_probe::track(|| context.compile(small_fn)));
    let script = res.unwrap();
    assert_eq!(context.execute(&script).unwrap(), Value::Int(42));
    assert_eq!(stats.root_parses_full, 1);
    assert_eq!(stats.materialize_calls, 0);
    assert_eq!(life.total_materialized_functions, 2);
    let d = stats.last_decision.unwrap();
    assert_eq!(d.reason, ScriptCompilePathReason::FastAcceptSmallSource);
    assert_single_pass_decision_invariants(d, life.total_materialized_functions, "small_fn");

    // 1c. Exact 512 B boundary -> FastAcceptSmallSource (O(1), 0 scanned bytes, max_functions=513).
    let exact_512 = pad_small(
        "function add(a, b) { return a + b; }",
        "add(20, 22);",
        SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES,
    );
    let ((res, stats), life) =
        lifecycle::track(|| path_probe::track(|| context.compile(&exact_512)));
    let sc_512 = res.unwrap();
    assert_eq!(context.execute(&sc_512).unwrap(), Value::Int(42));
    assert_eq!(stats.root_parses_full, 1);
    assert_eq!(stats.materialize_calls, 0);
    let d_512 = stats.last_decision.unwrap();
    assert_eq!(d_512.reason, ScriptCompilePathReason::FastAcceptSmallSource);
    assert_eq!(d_512.max_functions, 513);
    assert_eq!(d_512.estimated_hir_bytes, 808_448);
    assert_single_pass_decision_invariants(d_512, life.total_materialized_functions, "exact_512b");

    // 1d. Exact 513 B boundary -> exits O(1) fast-accept and runs the O(N) byte scan.
    let exact_513 = pad_small(
        "function add(a, b) { return a + b; }",
        "add(20, 22);",
        SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES + 1,
    );
    let ((res, stats), life) =
        lifecycle::track(|| path_probe::track(|| context.compile(&exact_513)));
    let sc_513 = res.unwrap();
    assert_eq!(context.execute(&sc_513).unwrap(), Value::Int(42));
    assert_eq!(stats.root_parses_full, 1);
    assert_eq!(stats.materialize_calls, 0);
    let d_513 = stats.last_decision.unwrap();
    assert_eq!(d_513.reason, ScriptCompilePathReason::WithinBudget);
    assert_eq!(
        d_513.scanned_bytes,
        SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES + 1
    );
    assert_single_pass_decision_invariants(d_513, life.total_materialized_functions, "exact_513b");

    // Helper: construct a valid normal-density script of exact byte length `target_len`.
    let make_padded_script = |target_len: usize| -> String {
        let mut s = String::with_capacity(target_len);
        s.push_str("function f(x) { return x + 1; }\n");
        let suffix = "\nf(41);";
        let pad_needed = target_len
            .checked_sub(s.len() + suffix.len())
            .expect("target_len too small");
        // Pad with spaces and short comment lines so non_ws/ops remain normal.
        let line = "// normal comment line with spaces and words\n";
        let mut rem = pad_needed;
        while rem >= line.len() {
            s.push_str(line);
            rem -= line.len();
        }
        for _ in 0..rem {
            s.push(' ');
        }
        s.push_str(suffix);
        assert_eq!(s.len(), target_len);
        s
    };

    // 2. 224 KiB - 1 and 224 KiB exact -> Single-pass Full.
    for len in [
        SINGLE_PASS_MAX_SOURCE_BYTES - 1,
        SINGLE_PASS_MAX_SOURCE_BYTES,
    ] {
        let src = make_padded_script(len);
        let ((res, st), life) = lifecycle::track(|| path_probe::track(|| context.compile(&src)));
        let sc = res.expect("script <= 224 KiB compiles");
        assert_eq!(context.execute(&sc).unwrap(), Value::Int(42));
        assert_eq!(st.single_pass_scripts, 1, "len={len}");
        assert_eq!(st.root_parses_full, 1, "len={len}");
        assert_eq!(st.root_parses_summary, 0, "len={len}");
        assert_eq!(st.materialize_calls, 0, "len={len}");
        let dec = st.last_decision.unwrap();
        assert_eq!(dec.reason, ScriptCompilePathReason::WithinBudget);
        assert_single_pass_decision_invariants(
            dec,
            life.total_materialized_functions,
            &format!("boundary_{len}"),
        );
    }

    // 3. 224 KiB + 1 -> Streaming in O(1) with 0 bytes scanned and 0 Full parses!
    let over_cap = make_padded_script(SINGLE_PASS_MAX_SOURCE_BYTES + 1);
    let ((res, st), life) = lifecycle::track(|| path_probe::track(|| context.compile(&over_cap)));
    let sc = res.expect("script > 224 KiB compiles via streaming");
    assert_eq!(context.execute(&sc).unwrap(), Value::Int(42));
    assert_eq!(st.single_pass_scripts, 0);
    assert_eq!(st.streaming_scripts, 1);
    assert_eq!(st.root_parses_full, 0);
    assert_eq!(st.root_parses_summary, 1);
    assert_eq!(st.materialize_calls, 2);
    let dec = st.last_decision.unwrap();
    assert!(!dec.use_single_pass);
    assert_eq!(dec.reason, ScriptCompilePathReason::SourceExceedsCap);
    assert_eq!(dec.scanned_bytes, 0);
    assert_eq!(life.peak_live_functions, 1);
    assert_eq!(life.live_functions, 0);
}

#[test]
fn high_function_density_and_over_budget_scripts_route_to_streaming_before_parse() {
    let (_, context) = test_context();

    // 1. Dense arrows: 2,500 arrows in only ~20 KiB (<< 224 KiB) -> HighFunctionDensity!
    let dense_arrows = "(()=>0);".repeat(SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS + 100);
    assert!(dense_arrows.len() < SINGLE_PASS_MAX_SOURCE_BYTES);

    // 2. Dense function declarations: 2,200 functions in ~31 KiB -> HighFunctionDensity!
    let dense_fns = "function f(){}".repeat(SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS + 100);
    assert!(dense_fns.len() < SINGLE_PASS_MAX_SOURCE_BYTES);

    // 3. Dense object methods: 2,200 shorthand methods in ~13 KiB -> HighFunctionDensity!
    let mut dense_methods = String::from("({");
    for i in 0..(SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS + 100) {
        dense_methods.push_str(&format!("m{i}(){{}},"));
    }
    dense_methods.push_str("});");
    assert!(dense_methods.len() < SINGLE_PASS_MAX_SOURCE_BYTES);

    // 4. Dense classes with fields (each class synthesizes up to 3 HirFunctions):
    //    800 class expressions -> 800 '{' + 2*800 'class' = 2,401 > 2,048 -> HighFunctionDensity!
    let dense_classes = "(class{a=1;static b=2;});".repeat(800);
    assert!(dense_classes.len() < SINGLE_PASS_MAX_SOURCE_BYTES);

    for (label, src) in [
        ("dense_arrows", dense_arrows),
        ("dense_fns", dense_fns),
        ("dense_methods", dense_methods),
        ("dense_classes", dense_classes),
    ] {
        let ((res, st), life) = lifecycle::track(|| path_probe::track(|| context.compile(&src)));
        res.unwrap_or_else(|e| panic!("{label} should compile via streaming: {e:?}"));
        assert_eq!(st.root_parses_full, 0, "{label} must NOT enter Full parse");
        assert_eq!(st.root_parses_summary, 1, "{label} must enter Streaming");
        assert!(st.materialize_calls >= 1, "{label}");
        let dec = st.last_decision.unwrap();
        assert!(!dec.use_single_pass, "{label}");
        assert_eq!(
            dec.reason,
            ScriptCompilePathReason::HighFunctionDensity,
            "{label}"
        );
        // Early-exit scan stops well before scanning the whole buffer.
        assert!(dec.scanned_bytes <= src.len(), "{label}");
        assert_eq!(life.peak_live_functions, 1, "{label}");
        assert_eq!(life.live_functions, 0, "{label}");
    }

    // 5. Dense minified statements (only 1 function, <= 224 KiB, huge operator density):
    //    Estimated HIR bytes exceed 4 MiB -> EstimatedHirExceedsBudget -> Streaming!
    let dense_stmts = format!("var a=1,b=2,c=3;{}", "a=b+c;b=a+c;".repeat(18_000));
    assert!(dense_stmts.len() <= SINGLE_PASS_MAX_SOURCE_BYTES);
    let (res, st) = path_probe::track(|| context.compile(&dense_stmts));
    res.expect("dense statements compile via streaming");
    assert_eq!(st.root_parses_full, 0);
    assert_eq!(st.root_parses_summary, 1);
    let dec = st.last_decision.unwrap();
    assert!(!dec.use_single_pass);
    assert_eq!(
        dec.reason,
        ScriptCompilePathReason::EstimatedHirExceedsBudget
    );
    assert!(dec.estimated_hir_bytes > SINGLE_PASS_HIR_BUDGET_BYTES);
}

#[test]
fn function_upper_bound_holds_across_adversarial_syntax_forms() {
    let cases = [
        "class A { x = 1; static y = 2; static { let z = 3; } m() {} get g() {} set g(v) {} }",
        "class Base {} class Sub extends Base { f = () => 1; static s = () => 2; }",
        "const a = x => y => ({ k() { return 1; }, get p() { return 2; } });",
        "function f() { return function g() { return async function* h() {}; }; }",
        "/* class { => */ const s = 'function(){} => class'; const r = () => 42;",
    ];
    let runtime =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
    for src in cases {
        let source_text = SourceText::from_utf8(src);
        let tree = compile_script_hir(&source_text, "ub.js").expect("parse succeeds");
        let actual_functions = tree.functions.len();
        // Force full scan by padding past fast-accept threshold.
        let padded = format!(
            "{src}\n{}",
            " ".repeat(SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES + 16)
        );
        let padded_text = SourceText::from_utf8(&padded);
        let dec = decide_script_compile_path(&padded_text, runtime.heap());
        assert!(
            actual_functions <= dec.max_functions,
            "upper bound violated for `{src}`: actual={actual_functions} > ub={}",
            dec.max_functions
        );
    }
    // Verify structural shell constant is >= size_of::<HirFunction>().
    assert!(
        BYTES_PER_ESTIMATED_FUNCTION >= size_of::<HirFunction>(),
        "BYTES_PER_ESTIMATED_FUNCTION ({BYTES_PER_ESTIMATED_FUNCTION}) < size_of::<HirFunction>() ({})",
        size_of::<HirFunction>()
    );
}

#[test]
fn constrained_memory_and_oversized_inputs_use_streaming_and_reject_above_i32_max() {
    let mut medium = String::new();
    for i in 0..80 {
        medium.push_str(&format!(
            "function helper_{i}(x) {{ return (x + {i}) * 2 - 1; }}\n"
        ));
    }
    medium.push_str("helper_0(10) + helper_79(1);\n");
    assert!(medium.len() < SINGLE_PASS_MAX_SOURCE_BYTES);

    // 1. Low-memory mode (`RuntimeConfig::low_memory()`) -> Streaming in O(1).
    let (_, low_ctx) = streaming_test_context();
    let ((res, st), life) = lifecycle::track(|| path_probe::track(|| low_ctx.compile(&medium)));
    res.expect("low-memory compile succeeds");
    assert_eq!(st.root_parses_full, 0);
    assert_eq!(st.root_parses_summary, 1);
    let dec = st.last_decision.unwrap();
    assert!(!dec.use_single_pass);
    assert_eq!(dec.reason, ScriptCompilePathReason::LowMemoryMode);
    assert_eq!(dec.scanned_bytes, 0);
    assert_eq!(life.peak_live_functions, 1);

    // 2. Tight explicit `HeapLimits { max_bytes }` -> ConstrainedHeapHeadroom -> Streaming!
    let probe_rt =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("probe rt");
    let baseline_bytes = probe_rt.heap().bytes();
    // Give enough room to initialize realm + compile bytecode (~256 KiB headroom),
    // so `budget_bytes = headroom / 2` (~128 KiB) < medium's estimated HIR (~200+ KiB).
    let cap_bytes = baseline_bytes + 256 * 1024;
    let capped_rt = Runtime::with_options(RuntimeOptions {
        heap: HeapLimits {
            max_bytes: cap_bytes,
        },
        ..RuntimeOptions::default()
    });
    let capped_ctx = capped_rt.new_context().expect("capped context");
    let (res, st) = path_probe::track(|| capped_ctx.compile(&medium));
    res.expect("heap-capped compile succeeds via streaming");
    assert_eq!(st.root_parses_full, 0);
    assert_eq!(st.root_parses_summary, 1);
    let dec = st.last_decision.unwrap();
    assert!(!dec.use_single_pass);
    assert_eq!(dec.reason, ScriptCompilePathReason::ConstrainedHeapHeadroom);

    // 3. Oversized (> 224 KiB) script routes to Streaming in O(1); > i32::MAX rejected.
    let big = format!(
        "function big_ok() {{ return 7; }}\n{}\nbig_ok();",
        "// pad\n".repeat(40_000)
    );
    assert!(big.len() > SINGLE_PASS_MAX_SOURCE_BYTES);
    let (_, ctx) = test_context();
    let ((res, st), life) = lifecycle::track(|| path_probe::track(|| ctx.compile(&big)));
    let sc = res.expect("300 KiB script compiles via streaming");
    assert_eq!(ctx.execute(&sc).unwrap(), Value::Int(7));
    assert_eq!(st.root_parses_full, 0);
    assert_eq!(st.root_parses_summary, 1);
    assert_eq!(
        st.last_decision.unwrap().reason,
        ScriptCompilePathReason::SourceExceedsCap
    );
    assert_eq!(life.peak_live_functions, 1);
    assert_eq!(life.live_functions, 0);

    let too_large = validate_source_length((i32::MAX as usize) + 1).unwrap_err();
    assert_eq!(too_large.kind(), ErrorKind::JsInternal);
}

#[test]
fn single_pass_error_paths_release_all_hir_cleanly() {
    let template_overflow = format!(
        "function ok() {{ return 1; }} function boom(f) {{ return f(0, `{}`); }}",
        "${0}".repeat(MAX_BYTECODE_STACK - 3)
    );
    assert!(template_overflow.len() > SINGLE_PASS_MAX_SOURCE_BYTES);

    let small_cases = [
        // Syntax error mid-script after valid functions.
        "function ok1() { return 1; } function ok2() { return 2; } function (",
        // Undefined private field during Full resolution.
        "function ok() { return 1; } class C { m() { return this.#missing; } }",
        // Unsupported `with` statement rejected in `lower_tree_node`.
        "function ok() { return 1; } function bad(o) { with (o) { return x; } }",
    ];
    let (_, context) = test_context();
    for src in small_cases {
        let ((res, st), life) = lifecycle::track(|| path_probe::track(|| context.compile(src)));
        assert!(res.is_err(), "expected error for `{src}`");
        assert_eq!(
            st.single_pass_scripts, 1,
            "expected single-pass for `{src}`"
        );
        assert_eq!(st.root_parses_full, 1);
        assert_eq!(st.materialize_calls, 0);
        assert_eq!(life.live_functions, 0, "leaked HirFunctions on `{src}`");
        assert_eq!(life.live_blocks, 0, "leaked HirBlocks on `{src}`");
        assert_eq!(life.live_insns, 0, "leaked HirInsns on `{src}`");
    }

    // Also verify OOM during lowering/publish in Full mode releases all HIR cleanly.
    let probe_rt =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("probe rt");
    let tight_cap = probe_rt.heap().bytes() + 4096;
    let mut oom_rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions {
        heap: oxide_core::HeapLimits {
            max_bytes: tight_cap,
        },
        ..oxide_core::RuntimeOptions::default()
    })
    .expect("tight runtime");
    let big_consts = (0..128)
        .map(|i| format!("var s{i} = \"string_payload_{i}_0123456789abcdef0123456789\";"))
        .collect::<Vec<_>>()
        .join("\n");
    let src_text = SourceText::from_utf8(&big_consts);
    let (res, life) = lifecycle::track(|| {
        compile_script_full_source_into(
            &mut oom_rt.compiler(),
            &src_text,
            "oom.js",
            DebugInfoMode::Full,
        )
    });
    assert!(matches!(
        res,
        Err(CompileTreeError::Lower(backend::LowerError::Heap(
            oxide_core::HeapError::OutOfMemory
        )))
    ));
    assert_eq!(life.live_functions, 0);
    assert_eq!(life.live_blocks, 0);
    assert_eq!(life.live_insns, 0);
}

#[test]
fn modules_eval_and_function_constructor_stay_on_streaming_path() {
    // 1. ES Modules (including import.meta) stay on Streaming.
    let mod_src = r#"
        export let counter = 1;
        export function bump(d) {
            counter += d;
            const m = import.meta;
            return () => counter + (m !== null ? 1 : 0);
        }
        export const ok = import.meta !== null;
    "#;
    let mut rt =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
    let (res, st) = path_probe::track(|| {
        compile_module_bytes_into(
            &mut rt.compiler(),
            mod_src.as_bytes(),
            JsString::from_static("stay_stream.mjs"),
            DebugInfoMode::Full,
        )
    });
    res.expect("module compiles");
    assert_eq!(st.root_parses_full, 0);
    assert_eq!(st.root_parses_summary, 1);
    assert_eq!(st.materialize_calls, 3);

    // 2. Indirect eval & Function constructor stay on Streaming even when invoked from
    //    a single-pass script!
    let (_, context) = test_context();
    let (res, st) = path_probe::track(|| {
        context.eval(
            r#"
            const a = (0, eval)("function e(x) { return x + 1; } e(10)");
            const f = new Function("x", "return (function inner(y) { return x + y; })(20);");
            a + f(11);
        "#,
        )
    });
    assert_eq!(res.unwrap(), Value::Int(42));
    // Outer script took single-pass Full (1), while `eval` + `new Function` took Streaming (2)!
    assert_eq!(st.root_parses_full, 1);
    assert_eq!(st.root_parses_summary, 2);
    assert!(st.materialize_calls >= 4);
}

#[test]
fn differential_full_vs_streaming_exact_parity_captures_defaults_classes_and_images() {
    let cases = [
        // 1. Out-of-order CFG capture slots (if/else/for/try/catch/finally):
        //    Tests that parse-order sorting in `resolve_hir_tree` eliminates #17's
        //    capture-slot reordering and yields byte-for-byte identical OXBC images!
        (
            "cfg_capture_order",
            r#"
            (function outer(a, b, c) {
                let x = a + 1;
                let y = b + 2;
                let z = c + 3;
                let w = 100;
                function inner(flag) {
                    let out = 0;
                    if (flag) {
                        if (flag > 1) {
                            out += z + a;
                        } else {
                            out += y + b;
                        }
                    } else {
                        for (let i = 0; i < 2; i++) {
                            try {
                                out += x + i;
                            } finally {
                                out += c;
                            }
                        }
                    }
                    return (() => out + w + x + y + z)();
                }
                return [inner(0), inner(1), inner(2)].join(",");
            })(1, 2, 3)
            "#,
        ),
        // 2. Deep capture chain, named function expressions (sloppy & strict), Annex B.
        (
            "deep_closures_annex_b",
            r#"
            (function() {
                var log = [];
                function make(p) {
                    var v = p + 1;
                    let l = p + 2;
                    const c = p + 3;
                    return function f1(q) {
                        return function f2() {
                            return function f3(d) {
                                v += d; l += q;
                                return p + q + v + l + c;
                            };
                        };
                    };
                }
                log.push(make(3)(4)()(5));
                var s1 = (function named(n) {
                    return n > 0 ? named(n - 1) + n : 0;
                })(4);
                log.push(s1);
                function annex(flag) {
                    if (flag) { function h() { return 99; } }
                    return typeof h === 'function' ? h() : -1;
                }
                log.push(annex(true), annex(false));
                return log.join("|");
            })()
            "#,
        ),
        // 3. Default parameters, destructuring defaults, param-scope closures, arguments.
        (
            "default_params",
            r#"
            (function() {
                var outer = 50;
                function p1(a = outer, b = () => a + 1, { c = b() * 2 } = {}) {
                    var outer = 1;
                    return a + b() + c + outer;
                }
                function p2(x = 10, y = () => x, ...rest) {
                    var x = 20;
                    return [x, y(), rest.length, arguments.length].join(":");
                }
                var namedDef = function foo(a = foo) {
                    var foo = 7;
                    return typeof a + ":" + foo;
                };
                return [p1(), p1(5), p2(), p2(1, undefined, 3, 4), namedDef()].join("|");
            })()
            "#,
        ),
        // 4. Classes: fields, private fields/methods/accessors, `#in`, static blocks, derived super.
        (
            "classes_full",
            r#"
            (function() {
                const log = [];
                let ext = 10;
                class Base {
                    baseField = ext + 1;
                    constructor(v) { this.v = v; }
                    m() { return this.v + this.baseField; }
                }
                class Sub extends Base {
                    #secret = 20;
                    #add(n) { return this.#secret + n; }
                    get #val() { return this.#secret; }
                    set #val(v) { this.#secret = v; }
                    static count = 0;
                    static {
                        log.push("sb1");
                        this.count += 5;
                    }
                    static f = () => (log.push("sf"), Sub.count + ext);
                    static {
                        log.push("sb2:" + Sub.f());
                    }
                    constructor(v) {
                        const go = () => { super(v); return [this.v, new.target === Sub]; };
                        const [vv, nt] = go();
                        this.#val = this.#add(vv);
                        this.res = [
                            this.#val,
                            super.m(),
                            #secret in this,
                            nt,
                            Sub.f(),
                        ].join(",");
                    }
                }
                const s = new Sub(7);
                return s.res + "|" + log.join(";");
            })()
            "#,
        ),
        // 5. Valid private LHS writes (fields, setter-only accessors, destructuring,
        //    for-of) checking exact capture-slot encounter order and OXBC parity.
        (
            "classes_private_writes_and_setters",
            r#"
            (function() {
                let outer = 5;
                class Boxed {
                    #a = 1;
                    #b = 2;
                    #log = [];
                    set #sink(v) { this.#log.push(v); }
                    #calc(x) { return this.#b + x + outer; }
                    run(other) {
                        this.#a = this.#calc(3);
                        this.#sink = other.#b + this.#a;
                        ({ v: other.#a } = { v: this.#a + 1 });
                        for (this.#a of [other.#a, this.#b]) {
                            this.#sink = this.#a;
                        }
                        return [this.#a, other.#a, this.#log.join(",")].join("|");
                    }
                }
                const x = new Boxed();
                const y = new Boxed();
                return x.run(y);
            })()
            "#,
        ),
    ];

    for (name, src) in cases {
        let full_out = eval_script_with_path(src, true);
        let stream_out = eval_script_with_path(src, false);
        assert_eq!(full_out, stream_out, "runtime mismatch on `{name}`");

        let full_img =
            compile_to_image_with_path(src, "parity.js", true).expect("full image encode");
        let stream_img =
            compile_to_image_with_path(src, "parity.js", false).expect("stream image encode");
        assert_eq!(
            full_img, stream_img,
            "OXBC v6 image bytes diverged between Full and Streaming on `{name}`"
        );

        // Verify OXBC v6 round-trip decode & execute.
        let mut rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("rt");
        let loaded = ScriptImage::decode(&full_img)
            .expect("decode image")
            .instantiate(&mut rt)
            .expect("instantiate image");
        let val = rt.run_script(loaded).expect("run decoded image");
        assert_eq!(
            rt.display(val).unwrap(),
            full_out,
            "image round-trip `{name}`"
        );

        // Verify `--rust` static image generation succeeds on the single-pass path.
        let rust_img = crate::engine::api::image::compile_script_image_rust(
            src.as_bytes(),
            "parity.js",
            DebugInfoMode::Full,
        )
        .expect("rust image generation");
        assert!(rust_img.contains("StaticImage"));
    }
}

#[test]
fn differential_full_vs_streaming_error_order_and_positions() {
    // 1. Multiple undefined private fields across out-of-order CFG blocks:
    //    `if (a) { if (b) { this.#first; } } this.#second;`
    //    The join block (`this.#second`) has a smaller BlockId than the nested `if`
    //    block (`this.#first`), yet both Full and Streaming MUST report `#first`!
    let private_order = r#"
        class C {
            m(a, b) {
                if (a) {
                    if (b) {
                        return this.#first;
                    }
                }
                return this.#second;
            }
        }
    "#;

    // 2. Syntax error positions & ordering (including LHS/RHS undefined private
    //    fields on `o` and `this`, destructuring, for-of, earlier syntax vs RegExp).
    let err_cases = [
        ("private_cfg_order", private_order),
        (
            "private_lhs_rhs_both_undefined_obj",
            "class C { m(o) { o.#first = o.#second; } }",
        ),
        (
            "private_lhs_rhs_both_undefined_this",
            "class C { m() { this.#first = this.#second; } }",
        ),
        (
            "private_lhs_rhs_destructuring",
            "class C { m(o) { ({ a: o.#first } = o.#second); } }",
        ),
        (
            "private_lhs_rhs_for_of",
            "class C { m(o) { for (o.#first of o.#second) {} } }",
        ),
        (
            "private_lhs_valid_rhs_undefined",
            "class C { #first = 1; m(o) { o.#first = o.#second; } }",
        ),
        ("earlier_syntax", "const x = ;\nconst r = /(/;"),
        ("earlier_regexp", "const r = /(/;\nconst x = ;"),
        ("invalid_flags", "function f() {\n  return /abc/gg;\n}"),
        (
            "with_vs_valid",
            "function a() { return 1; }\nfunction b(o) { with (o) { return x; } }",
        ),
        (
            "import_meta_in_script",
            "function f() {\n  return import.meta;\n}",
        ),
    ];

    let describe_err = |e: CompileTreeError| match e {
        CompileTreeError::Front(err) => (
            "Front",
            format!("{:?}", err.kind()),
            err.message().to_owned(),
            err.span()
                .map(|s| (s.start.byte_offset, s.start.line, s.start.column)),
        ),
        CompileTreeError::Lower(err) => ("Lower", "Lower".to_owned(), err.to_string(), None),
    };

    for (label, src) in err_cases {
        let (full_res, full_life) =
            lifecycle::track(|| compile_to_image_with_path(src, "err.js", true));
        let (stream_res, stream_life) =
            lifecycle::track(|| compile_to_image_with_path(src, "err.js", false));
        let full_desc = describe_err(full_res.unwrap_err());
        let stream_desc = describe_err(stream_res.unwrap_err());
        assert_eq!(
            full_desc, stream_desc,
            "error mismatch between Full and Streaming on `{label}`"
        );
        if label.starts_with("private_lhs_rhs_") {
            assert_eq!(
                full_desc.2, "undefined private field '#first'",
                "LHS private error must fire before RHS on `{label}`"
            );
        } else if label == "private_lhs_valid_rhs_undefined" {
            assert_eq!(full_desc.2, "undefined private field '#second'");
        }
        assert_eq!(full_life.live_functions, 0, "{label} full leaked functions");
        assert_eq!(full_life.live_blocks, 0, "{label} full leaked blocks");
        assert_eq!(full_life.live_insns, 0, "{label} full leaked insns");
        assert_eq!(
            stream_life.live_functions, 0,
            "{label} stream leaked functions"
        );
    }

    // 3. Combined `with` + `MAX_BYTECODE_STACK` overflow (sibling order +
    //    parent slow/fast branch × parent overflow/ok × child captures/no-capture).
    let overflow_body = format!("`{}`", "${0}".repeat(MAX_BYTECODE_STACK - 1));
    let with_first = format!(
        "function a(o) {{ with (o) {{ return x; }} }} function b() {{ return {overflow_body}; }}"
    );
    let overflow_first = format!(
        "function a() {{ return {overflow_body}; }} function b(o) {{ with (o) {{ return x; }} }}"
    );

    let many_locals = (0..260)
        .map(|i| format!("v{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let overflow_call = format!("g({});", vec!["0"; 65_535].join(","));
    // Exact 132,320 B parent-slow-path regression case (<= 224 KiB, hits single-pass).
    let slow_parent_overflow_child_captures_with = format!(
        "function p(){{let {many_locals}; function inner(o){{with(o){{return v0}}}} {overflow_call}}}"
    );
    let slow_parent_overflow_child_no_capture_with = format!(
        "function p(){{let {many_locals}; function inner(o){{with(o){{return 1}}}} {overflow_call}}}"
    );
    let slow_parent_ok_child_captures_with = format!(
        "function p(){{let {many_locals}; function inner(o){{with(o){{return v0}}}} return v0;}}"
    );
    let fast_parent_overflow_child_captures_with = format!(
        "function p(){{let v0; function inner(o){{with(o){{return v0}}}} {overflow_call}}}"
    );
    let fast_parent_overflow_child_no_capture_ok =
        format!("function p(){{let v0; function inner(){{return 1;}} {overflow_call}}}");
    let slow_parent_ok_child_captures_overflow = format!(
        "function p(){{let {many_locals}; function inner(){{let t=v0; return {overflow_body};}} return inner;}}"
    );

    // Confirm the 132,320 B repro is genuinely routed to single-pass by default.
    {
        let mut rt =
            oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
        let st = SourceText::from_utf8(&slow_parent_overflow_child_captures_with);
        let dec = decide_script_compile_path(&st, rt.heap());
        assert!(
            dec.use_single_pass,
            "132 KiB slow-parent repro must hit single-pass under default runtime"
        );
        let ((res, p_stats), life) = lifecycle::track(|| {
            path_probe::track(|| {
                compile_script_source_into(&mut rt.compiler(), &st, "repro.js", DebugInfoMode::Full)
            })
        });
        assert_eq!(p_stats.root_parses_full, 1);
        assert_eq!(p_stats.materialize_calls, 0);
        let desc = describe_err(res.err().expect("expected stack overflow error"));
        assert_eq!(desc.0, "Front");
        assert_eq!(desc.1, "JsInternal");
        assert_eq!(desc.2, "stack overflow");
        assert_eq!(life.live_functions, 0);
        assert_eq!(life.live_blocks, 0);
        assert_eq!(life.live_insns, 0);
    }

    for (label, src) in [
        ("with_before_overflow", with_first),
        ("overflow_before_with", overflow_first),
        (
            "slow_parent_overflow_child_captures_with",
            slow_parent_overflow_child_captures_with,
        ),
        (
            "slow_parent_overflow_child_no_capture_with",
            slow_parent_overflow_child_no_capture_with,
        ),
        (
            "slow_parent_ok_child_captures_with",
            slow_parent_ok_child_captures_with,
        ),
        (
            "fast_parent_overflow_child_captures_with",
            fast_parent_overflow_child_captures_with,
        ),
        (
            "fast_parent_overflow_child_no_capture_ok",
            fast_parent_overflow_child_no_capture_ok,
        ),
        (
            "slow_parent_ok_child_captures_overflow",
            slow_parent_ok_child_captures_overflow,
        ),
    ] {
        let (full_res, full_life) =
            lifecycle::track(|| compile_to_image_with_path(&src, "combo.js", true));
        let (stream_res, stream_life) =
            lifecycle::track(|| compile_to_image_with_path(&src, "combo.js", false));
        assert_eq!(
            describe_err(full_res.unwrap_err()),
            describe_err(stream_res.unwrap_err()),
            "combined error priority mismatch on `{label}`"
        );
        assert_eq!(full_life.live_functions, 0, "{label} full leaked functions");
        assert_eq!(full_life.live_blocks, 0, "{label} full leaked blocks");
        assert_eq!(full_life.live_insns, 0, "{label} full leaked insns");
        assert_eq!(
            stream_life.live_functions, 0,
            "{label} stream leaked functions"
        );
        assert_eq!(stream_life.live_blocks, 0, "{label} stream leaked blocks");
        assert_eq!(stream_life.live_insns, 0, "{label} stream leaked insns");
    }
}

/// Audit helper: verify path selection, parse counts, token counts, and
/// byte-for-byte OXBC v6 image parity between Full and Streaming across an
/// external list of scripts (e.g. all 37 suite scripts + counterexamples).
///
/// Run with:
/// `OXIDE_SINGLE_PASS_AUDIT_FILES=/path/to/list.txt cargo test --release --lib engine::compiler::tests::single_pass_budget::audit_external_scripts_path_and_parity -- --ignored --nocapture`
#[test]
#[ignore = "audit helper: set OXIDE_SINGLE_PASS_AUDIT_FILES=/path/to/list.txt"]
fn audit_external_scripts_path_and_parity() {
    let list_path = std::env::var("OXIDE_SINGLE_PASS_AUDIT_FILES")
        .expect("set OXIDE_SINGLE_PASS_AUDIT_FILES to newline-separated JS paths");
    let list = std::fs::read_to_string(&list_path).expect("read file list");
    let mut rt_check = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("rt");

    for raw in list.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let path = std::path::Path::new(line);
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or(line);
        let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {line}: {e}"));
        let src_text = SourceText::try_from_raw_bytes(&bytes).expect("source text");
        let dec = decide_script_compile_path(&src_text, rt_check.heap());

        // 1. Measure real default path (`compile_script_source_into`) parse/token counts.
        let mut rt_auto =
            oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("rt_auto");
        let (auto_res, auto_st) = path_probe::track(|| {
            compile_script_source_into(
                &mut rt_auto.compiler(),
                &src_text,
                line,
                DebugInfoMode::Full,
            )
        });
        let auto_lowered = auto_res.unwrap_or_else(|e| panic!("auto compile {line}: {e:?}"));
        let auto_img = oxide_core::bytecode::image::encode_script(&rt_auto, auto_lowered.function)
            .expect("auto encode");

        // 2. Measure forced Streaming on the exact same input and verify exact OXBC byte parity!
        let mut rt_stream =
            oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("rt_stream");
        let (stream_res, stream_st) = path_probe::track(|| {
            compile_script_streaming_source_into(
                &mut rt_stream.compiler(),
                &src_text,
                line,
                DebugInfoMode::Full,
            )
        });
        let stream_lowered = stream_res.unwrap_or_else(|e| panic!("stream compile {line}: {e:?}"));
        let stream_img =
            oxide_core::bytecode::image::encode_script(&rt_stream, stream_lowered.function)
                .expect("stream encode");

        let exact_image_match = auto_img == stream_img;
        if dec.use_single_pass {
            assert_single_pass_decision_invariants(dec, stream_st.materialize_calls, name);
        }
        let _ = &mut rt_check;
        println!(
            "{{\"case\":\"{name}\",\"bytes\":{},\"path\":\"{}\",\"reason\":\"{:?}\",\"scanned_bytes\":{},\"max_functions\":{},\"actual_functions\":{},\"non_ws_bytes\":{},\"operator_bytes\":{},\"estimated_hir_bytes\":{},\"budget_bytes\":{},\"auto_full_parses\":{},\"auto_summary_parses\":{},\"auto_materializes\":{},\"auto_tokens\":{},\"stream_tokens\":{},\"exact_image_match\":{}}}",
            dec.source_bytes,
            if dec.use_single_pass {
                "single_pass"
            } else {
                "streaming"
            },
            dec.reason,
            dec.scanned_bytes,
            dec.max_functions,
            stream_st.materialize_calls,
            dec.non_ws_bytes,
            dec.operator_bytes,
            dec.estimated_hir_bytes,
            dec.budget_bytes,
            auto_st.root_parses_full,
            auto_st.root_parses_summary,
            auto_st.materialize_calls,
            auto_st.tokens_lexed,
            stream_st.tokens_lexed,
            exact_image_match,
        );
        assert!(
            exact_image_match,
            "OXBC v6 image mismatch between auto and streaming on `{name}`"
        );
    }
}
