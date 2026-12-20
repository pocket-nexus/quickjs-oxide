#![cfg(feature = "precise-rc")]

use oxide_core::{PreciseRcMode, PreciseRcStats, Runtime, RuntimeConfig, Value};
use quickjs_oxide::engine::api::image::compile_script_image;

fn run(source: &str, mode: PreciseRcMode) -> (Value, PreciseRcStats) {
    let bytes = compile_script_image(source.as_bytes(), "ownership.js").unwrap();
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory().with_precise_rc(mode)).unwrap();
    let script = rt.load_image(&bytes).unwrap();
    let value = rt
        .run_script(script)
        .unwrap_or_else(|e| panic!("{source}: {e:?}"));
    (value, rt.precise_rc_stats())
}

const MODES: [PreciseRcMode; 5] = [
    PreciseRcMode::Off,
    PreciseRcMode::Shadow,
    PreciseRcMode::EscapeOnCopy,
    PreciseRcMode::Release,
    PreciseRcMode::LastUse,
];

const TWICE: &str = r#"
    function sumTwice(x) {
        let first = { n: x };
        let second = first;
        const left = second.n;
        second = null;
        const right = first.n;
        first = null;
        return left + right;
    }
    sumTwice(7)
"#;

#[test]
fn shadow_checks_real_compiled_aliases_and_the_literal_temporary() {
    let (result, stats) = run(TWICE, PreciseRcMode::Shadow);
    assert_eq!(result, Value::int32(14));
    // The emitter keeps t0 as an owner until the final Add overwrites it.
    assert_eq!(stats.admitted, 1);
    assert_eq!(stats.copies, 2);
    assert_eq!(stats.recovered_unique, 1);
    assert_eq!(stats.last_drops, 1);
    assert!(stats.shadow_checks > 3);
}

#[test]
fn shadow_preserves_effects_and_escapes() {
    for body in [
        "let a = {n: 1}; let w = new WeakMap([[a, 2]]); return w.get(a)",
        "let a = {n: 2}; return (() => a.n)()",
        "let a = {x: 1, y: 2}; a = {...a, x: (a.y = 100)}; return a.y",
        "let a = {x: 2}; try { a = {...a, x: 3, y: fail()} } catch { return a.x }",
        "let a = {n: 2}; let b = a; return read(a, () => { a = b = null })",
        "let a = {n: {x: 2}}; return a.n.x",
        "let a = {n: 2}; return a.inherited",
    ] {
        let source = format!(
            r#"
            function fail() {{ throw 0 }}
            function read(v, f) {{ f(); return v.n }}
            Object.defineProperty(Object.prototype, 'inherited', {{ get() {{ return this.n }} }});
            function f() {{ {body} }}
            f()
        "#
        );
        for mode in MODES {
            assert_eq!(run(&source, mode).0, Value::int32(2), "{body}");
        }
    }
}

#[test]
fn eval_remains_a_host_decision() {
    let image = compile_script_image(
        b"function f(){let a = {n: 2}; return eval('40') + a.n} f()",
        "dynamic.js",
    )
    .unwrap();
    for mode in MODES {
        let mut rt = Runtime::with_config(RuntimeConfig::default().with_precise_rc(mode)).unwrap();
        let script = rt.load_image(&image).unwrap();
        assert!(rt.run_script(script).is_err());
        quickjs_oxide::engine::api::image::install_dynamic_compiler(&mut rt);
        let script = rt.load_image(&image).unwrap();
        assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
    }
}

#[cfg(feature = "static-code")]
#[test]
fn static_instructions_use_relocated_keys_and_stay_read_only() {
    use oxide_core::bytecode::image::{StaticImage, encode_static_script};
    use quickjs_oxide::engine::api::image::compile_script_for_runtime;
    let mut host = Runtime::with_config(RuntimeConfig::default()).unwrap();
    let fun = compile_script_for_runtime(&mut host, TWICE.as_bytes(), "static.js").unwrap();
    let data = encode_static_script(&host, fun).unwrap();
    let image = StaticImage {
        metadata: data.metadata.leak(),
        instructions: data.instructions.leak(),
    };
    let before = image.instructions.to_vec();
    let mut rt =
        Runtime::with_config(RuntimeConfig::default().with_precise_rc(PreciseRcMode::Shadow))
            .unwrap();
    rt.heap_mut().intern_pinned("different_key").unwrap();
    let script = rt.load_static_image(image).unwrap();
    assert_eq!(rt.run_script(script), Ok(Value::int32(14)));
    assert_eq!(rt.precise_rc_stats().last_drops, 1);
    assert_eq!(image.instructions, before);
}

#[test]
fn sharing_temporarily_preserves_early_release() {
    for mode in MODES {
        let (value, stats) = run(TWICE, mode);
        assert_eq!(value, Value::int32(14));
        assert_eq!(
            stats.released,
            u64::from(matches!(
                mode,
                PreciseRcMode::Release | PreciseRcMode::LastUse
            ))
        );
        if mode == PreciseRcMode::EscapeOnCopy {
            assert_eq!(stats.escapes, 1);
        }
    }
}

#[test]
fn returned_and_thrown_records_survive_frame_cleanup_and_collection() {
    for source in [
        "function make(n){return {x:n}} make(42)",
        "function fail(n){throw {x:n}} fail(42)",
    ] {
        let bytes = compile_script_image(source.as_bytes(), "exit.js").unwrap();
        let mut rt = Runtime::with_config(
            RuntimeConfig::low_memory().with_precise_rc(PreciseRcMode::Release),
        )
        .unwrap();
        let script = rt.load_image(&bytes).unwrap();
        let result = rt.run_script(script);
        assert_eq!(result.is_err(), source.contains("throw"));
        let object = result.unwrap_or_else(|e| e.0);
        let root = rt.hold(object);
        rt.run_gc();
        let x = rt.heap_mut().property_key("x").unwrap();
        let found = rt
            .native_cx()
            .get(object.as_object().unwrap(), x, object)
            .unwrap();
        assert_eq!(found, Value::int32(42));
        assert_eq!(rt.precise_rc_stats().released, 0);
        rt.release(root);
        rt.run_gc();
    }
}

#[test]
fn last_use_moves_the_temporary_and_borrows_for_the_read() {
    let (value, stats) = run(TWICE, PreciseRcMode::LastUse);
    assert_eq!(value, Value::int32(14));
    assert_eq!(stats.moves, 1);
    assert_eq!(stats.borrows, 1);
    assert_eq!(stats.copies, 0);
    assert_eq!(stats.last_reads, 1);
    assert_eq!(stats.released, 1);
}

#[test]
fn last_use_proves_both_loop_successors_before_dropping() {
    let source = r#"
        function sum(x) {
            let s = 0;
            for (let i = 0; i < x; i++) {
                let a = {n:i, m:x};
                let b = a;
                s += b.n + a.m;
            }
            return s;
        }
        sum(6)
    "#;
    // With only two temporary registers the compound expression spills
    // through a heap edge. Keep that negative case and a local positive one.
    if cfg!(feature = "register-stress") {
        let (value, spilled) = run(source, PreciseRcMode::LastUse);
        assert_eq!(value, Value::int32(51));
        assert_eq!(spilled.escapes, 6);
        assert_eq!(spilled.last_drops, 0);
    }
    let local = source.replace("s += b.n + a.m", "s += b.n; s += a.m");
    let (control, release) = run(&local, PreciseRcMode::Release);
    let (value, last) = run(&local, PreciseRcMode::LastUse);
    assert_eq!(value, Value::int32(51));
    assert_eq!(control, value);
    assert_eq!(release.last_drops, 0);
    assert_eq!(last.moves, 6);
    assert_eq!(last.borrows, 6);
    assert_eq!(last.last_drops, 6);
    assert_eq!(last.released + last.deferred, 6);
}

#[test]
fn a_live_successor_or_unknown_consumer_keeps_its_operand() {
    for tail in [
        "let n = b.n; if (flag) return a.n + n; return b.n + n",
        "let n = b.n; if (flag) return b.n + n; return a.n + n",
        "return inspect(b) + a.n",
        "let n = b.n; return b === a ? n + a.n : 0",
        "return b.missing + a.n",
    ] {
        let source = format!(
            r#"
            function inspect(x) {{ return x.n }}
            Object.defineProperty(Object.prototype, "missing", {{get() {{return this.n}}}});
            function f(flag) {{let a = {{n: 21}}; let b = a; {tail}}}
            f(true) + f(false)
        "#
        );
        assert_eq!(
            run(&source, PreciseRcMode::LastUse).0,
            Value::int32(84),
            "{tail}"
        );
    }
}
