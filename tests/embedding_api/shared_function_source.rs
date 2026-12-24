//! End-to-end verification of shared function source text, byte-exact
//! `Function.prototype.toString()`, small-closure detachment, and tight heap
//! cap behavior through the public embedding API.

use quickjs_oxide::engine::api::core::{Runtime, RuntimeConfig, Value};

fn eval_text(ctx: &quickjs_oxide::engine::api::core::Context, script: &str) -> String {
    match ctx.eval(script).expect("script should succeed") {
        Value::String(text) => text.to_string(),
        other => panic!("expected string, got {other:?}"),
    }
}

#[test]
fn nested_functions_share_backing_source_and_preserve_exact_tostring() {
    let mut body = String::from(
        "function outer(x) {\n\
         // comment with CJK 中文 and emoji 🚀\n\
         const a = (y) => {\n\
             function mid(z) {\n\
                 class Box {\n\
                     get val() { return x + y + z; }\n\
                     async *gen(k) { yield k; }\n\
                 }\n\
                 return { Box, leaf: function leaf() { return /* keep */ 42; } };\n\
             }\n\
             return mid;\n\
         };\n\
         return a;\n\
     }\n",
    );
    for i in 0..40 {
        body.push_str(&format!(
            "function pad{i}() {{ return function inner{i}() {{ return function deep{i}() {{ return {i}; }}; }}; }}\n"
        ));
    }
    body.push_str(
        "const m = outer(1)(2)(3);\n\
         const desc = Object.getOwnPropertyDescriptor(m.Box.prototype, 'val');\n\
         [outer.toString(), outer(1).toString(), m.Box.toString(), desc.get.toString(), m.Box.prototype.gen.toString(), m.leaf.toString()].join('\\n===\\n');",
    );

    let rt = Runtime::new();
    let ctx = rt.context();
    let result = eval_text(&ctx, &body);
    let parts: Vec<&str> = result.split("\n===\n").collect();
    assert_eq!(parts.len(), 6);
    assert!(parts[0].starts_with("function outer(x) {"));
    assert!(parts[0].contains("// comment with CJK 中文 and emoji 🚀"));
    assert!(parts[0].ends_with('}'));
    assert!(parts[1].starts_with("(y) => {"));
    assert!(parts[2].starts_with("class Box {"));
    assert_eq!(parts[3], "get val() { return x + y + z; }");
    assert_eq!(parts[4], "async *gen(k) { yield k; }");
    assert_eq!(parts[5], "function leaf() { return /* keep */ 42; }");

    let report = rt.memory_report().unwrap();
    assert_eq!(report.code.source_bytes, body.len());
}

#[test]
fn sparse_and_trailing_scripts_avoid_retaining_unrelated_top_level_data() {
    let big_data = "0,".repeat(50_000);
    let sparse = format!(
        "function first() {{ return 1; }}\nconst data = [{big_data}];\nfunction last() {{ return 2; }}\nfirst.toString() + '|' + last.toString();"
    );
    let rt = Runtime::new();
    let ctx = rt.context();
    assert_eq!(
        eval_text(&ctx, &sparse),
        "function first() { return 1; }|function last() { return 2; }"
    );
    let report = rt.memory_report().unwrap();
    assert!(
        report.code.source_bytes < 128,
        "sparse functions should not retain 100 KiB data; got {} bytes",
        report.code.source_bytes
    );

    let trailing = format!(
        "const data = [{big_data}];\nfunction a() {{ return function b() {{ return 3; }}; }}\na.toString() + '|' + a().toString();"
    );
    let rt2 = Runtime::new();
    let ctx2 = rt2.context();
    assert_eq!(
        eval_text(&ctx2, &trailing),
        "function a() { return function b() { return 3; }; }|function b() { return 3; }"
    );
    let report2 = rt2.memory_report().unwrap();
    assert!(
        report2.code.source_bytes < 128,
        "trailing nested functions should trim 100 KiB leading data; got {} bytes",
        report2.code.source_bytes
    );
}

#[test]
fn dynamic_eval_detaches_surviving_small_closure_and_stays_under_tight_cap() {
    let mut config = RuntimeConfig::low_memory();
    config.options.heap.max_bytes = 768 << 10;
    let rt = Runtime::try_with_config(config).unwrap();
    let ctx = rt.context();

    // Repeatedly eval a ~48 KiB multi-function script and keep only a tiny
    // closure from each iteration. Without detachment, 40 iterations would pin
    // ~1.9 MiB and blow the 768 KiB cap.
    let script = r#"
        const kept = [];
        const pad = "/* " + "x".repeat(48 * 1024) + " */";
        for (let i = 0; i < 40; i++) {
            const src = "'use strict';\n"
                      + "function big1(){" + pad + "return " + i + ";}\n"
                      + "function big2(){return big1();}\n"
                      + "(() => " + i + ")";
            kept.push(eval(src));
        }
        kept.map((fn, idx) => fn() === idx && fn.toString() === "() => " + idx).every(Boolean)
            ? "ok:" + kept.length
            : "fail";
    "#;
    assert_eq!(eval_text(&ctx, script), "ok:40");
    rt.run_gc().unwrap();
    let report = rt.memory_report().unwrap();
    assert!(report.reserved_bytes() <= 768 << 10);
    assert!(
        report.code.dynamic_bytes < 64 * 1024,
        "detached small closures should not retain 1.9 MiB; dynamic_bytes = {}",
        report.code.dynamic_bytes
    );
}

#[test]
fn lone_surrogates_in_shared_and_detached_dynamic_functions_round_trip() {
    let rt = Runtime::new();
    let ctx = rt.context();

    let script = r#"
        const hi = "\ud800";
        const lo = "\udc00";
        const pad = "x".repeat(16 * 1024);
        const src = "'use strict';\n"
                  + "function big() { return '" + pad + hi + "'; }\n"
                  + "function keep() { return '" + hi + "A" + lo + "'; }\n"
                  + "keep;";
        globalThis.kept = eval(src);
        const before = globalThis.kept.toString();
        const codes = (s) => Array.from({length: s.length}, (_, i) => s.charCodeAt(i).toString(16)).join(",");
        codes(before);
    "#;
    let before = eval_text(&ctx, script);

    rt.run_gc().unwrap();
    let report = rt.memory_report().unwrap();
    assert!(
        report.code.dynamic_bytes < 4096,
        "expected keep() to detach from 16 KiB buffer; dynamic_bytes = {}",
        report.code.dynamic_bytes
    );

    let after = eval_text(
        &ctx,
        "Array.from({length: globalThis.kept.toString().length}, (_, i) => globalThis.kept.toString().charCodeAt(i).toString(16)).join(',')",
    );
    assert_eq!(before, after);
    assert!(after.contains("d800"));
    assert!(after.contains("dc00"));
}
