#![cfg(feature = "precise-rc")]

use oxide_core::{PreciseRcMode, PreciseRcStats, Runtime, RuntimeConfig, Value};
use quickjs_oxide::engine::api::image::compile_script_image;

fn run(source: &str, mode: PreciseRcMode) -> (Value, Option<PreciseRcStats>) {
    let bytes = compile_script_image(source.as_bytes(), "ownership.js").unwrap();
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory().with_precise_rc(mode)).unwrap();
    let script = rt.load_image(&bytes).unwrap();
    let value = rt
        .run_script(script)
        .unwrap_or_else(|e| panic!("{source}: {e:?}"));
    let stats = rt.precise_rc_stats();
    #[cfg(feature = "precise-rc-stats")]
    assert!(stats.is_some());
    (value, stats)
}

const MODES: [PreciseRcMode; 7] = [
    PreciseRcMode::Off,
    PreciseRcMode::Shadow,
    PreciseRcMode::EscapeOnCopy,
    PreciseRcMode::Release,
    PreciseRcMode::LastUse,
    PreciseRcMode::Reuse,
    PreciseRcMode::Loops,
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
    if let Some(stats) = stats {
        assert_eq!(stats.admitted, 1);
        assert_eq!(stats.copies, 2);
        assert_eq!(stats.recovered_unique, 1);
        assert_eq!(stats.last_drops, 1);
        assert!(stats.shadow_checks > 3);
    }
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
    if let Some(stats) = rt.precise_rc_stats() {
        assert_eq!(stats.last_drops, 1);
    }
    assert_eq!(image.instructions, before);
}

#[test]
fn sharing_temporarily_preserves_early_release() {
    for mode in MODES {
        let (value, stats) = run(TWICE, mode);
        assert_eq!(value, Value::int32(14));
        if let Some(stats) = stats {
            assert_eq!(
                stats.released,
                u64::from(matches!(
                    mode,
                    PreciseRcMode::Release
                        | PreciseRcMode::LastUse
                        | PreciseRcMode::Reuse
                        | PreciseRcMode::Loops
                ))
            );
            if mode == PreciseRcMode::EscapeOnCopy {
                assert_eq!(stats.escapes, 1);
            }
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
        if let Some(stats) = rt.precise_rc_stats() {
            assert_eq!(stats.released, 0);
        }
        rt.release(root);
        rt.run_gc();
    }
}

#[test]
fn last_use_moves_the_temporary_and_borrows_for_the_read() {
    let (value, stats) = run(TWICE, PreciseRcMode::LastUse);
    assert_eq!(value, Value::int32(14));
    if let Some(stats) = stats {
        assert_eq!(stats.moves, 1);
        assert_eq!(stats.borrows, 1);
        assert_eq!(stats.copies, 0);
        assert_eq!(stats.last_reads, 1);
        assert_eq!(stats.released, 1);
    }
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
        if let Some(spilled) = spilled {
            assert_eq!(spilled.escapes, 6);
            assert_eq!(spilled.last_drops, 0);
        }
    }
    let local = source.replace("s += b.n + a.m", "s += b.n; s += a.m");
    let (control, release) = run(&local, PreciseRcMode::Release);
    let (value, last) = run(&local, PreciseRcMode::LastUse);
    assert_eq!(value, Value::int32(51));
    assert_eq!(control, value);
    if let (Some(release), Some(last)) = (release, last) {
        assert_eq!(release.last_drops, 0);
        assert_eq!(last.moves, 6);
        assert_eq!(last.borrows, 6);
        assert_eq!(last.last_drops, 6);
        assert_eq!(last.released, 6);
        assert_eq!(last.deferred, 0);
    }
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

#[test]
fn replacement_reuses_only_a_private_record_with_the_same_layout() {
    for body in [
        "let s = {x: n}; s = {x: s.x + 1}; return s.x",
        "let s = {x: n, y: 0}; s = {...s, x: s.x + 1}; return s.x + s.y",
        "let s = {x: 9, y: n}; s = {...s, x: s.y + 1}; return s.x",
    ] {
        let source = format!("function f(n) {{ {body} }} f(41)");
        let (control, before) = run(&source, PreciseRcMode::LastUse);
        let (value, after) = run(&source, PreciseRcMode::Reuse);
        assert_eq!(control, Value::int32(42));
        assert_eq!(control, value);
        if let (Some(before), Some(after)) = (before, after) {
            assert_eq!(before.reused, 0);
            assert_eq!(after.reused, 1, "{body}");
            assert_eq!(after.last_drops, 1);
        }
    }
}

#[test]
fn alias_identity_and_fallible_initializers_are_preserved_on_a_miss() {
    for body in [
        "let s = {x: 1}; let alias = s; s = {x: s.x + 1}; return s !== alias && alias.x === 1",
        "let s = {x: 1}; const w = new WeakMap([[s, 1]]); s = {...s, x: s.x + 1}; return !w.has(s)",
        "let s = {x: 1}; s = {y: s.x + 1}; return !('x' in s) && s.y === 2",
        "let s = {x: 1, y: 3}; s = {x: s.x + 1}; return !('y' in s)",
        "let s = {x: 2147483647}; s = {x: s.x + 1}; return s.x === 2147483648",
        "let s = {x: 1, y: 2}; s = {...s, x: (s.y = 100)}; return s.y === 2",
        "let s = {x: 1}; try { s = {...s, x: s.x + 1, y: fail()} } catch { return s.x === 1 && calls === 1 }",
        "let s = {get x(){calls++; return 1}}; s = {...s, x: s.x + 1}; return s.x === 2 && calls === 2",
        "let sym = Symbol(); let s = {[sym]: 7, x: 1}; s = {...s, x: s.x + 1}; return s[sym] === 7",
    ] {
        let source = format!(
            "let calls = 0; function fail() {{ calls++; throw 0 }} function f() {{ {body} }} f()"
        );
        let (value, stats) = run(&source, PreciseRcMode::Reuse);
        assert_eq!(value, Value::TRUE, "{body}");
        if let Some(stats) = stats {
            assert_eq!(stats.reused, 0, "{body}");
        }
    }
}

#[cfg(feature = "static-code")]
#[test]
fn a_reused_static_record_can_escape_with_its_field_order_and_value_intact() {
    use oxide_core::bytecode::image::{StaticImage, encode_static_script};
    use quickjs_oxide::engine::api::image::compile_script_for_runtime;
    let source = br#"
        function make(x) {
            let s = {b: 7, a: x};
            s = {...s, a: s.a + 1};
            return s;
        }
        let result = make(41);
        Object.keys(result).join() === 'b,a' && result.a === 42 && result.b === 7
    "#;
    let mut host = Runtime::with_config(RuntimeConfig::default()).unwrap();
    let fun = compile_script_for_runtime(&mut host, source, "replace.js").unwrap();
    let data = encode_static_script(&host, fun).unwrap();
    let image = StaticImage {
        metadata: data.metadata.leak(),
        instructions: data.instructions.leak(),
    };
    let before = image.instructions.to_vec();
    let mut rt =
        Runtime::with_config(RuntimeConfig::low_memory().with_precise_rc(PreciseRcMode::Reuse))
            .unwrap();
    rt.heap_mut().intern_pinned("relocate").unwrap();
    let entry = rt.load_static_image(image).unwrap();
    assert_eq!(rt.run_script(entry), Ok(Value::TRUE));
    if let Some(stats) = rt.precise_rc_stats() {
        assert_eq!(stats.reused, 1);
        assert_eq!(stats.released, 0);
    }
    rt.run_gc();
    assert_eq!(image.instructions, before);
}

const UPDATE: &str = r#"
    function update(n) {
        let s = {x: 1, y: 7};
        for (let i = 0; i < n; ++i) {
            s = {...s, x: s.x + 1};
        }
        return s.x + s.y;
    }
    update(18)
"#;

#[test]
fn numeric_loop_rechecks_ownership_on_each_taken_edge() {
    let (control, before) = run(UPDATE, PreciseRcMode::Reuse);
    let (value, after) = run(UPDATE, PreciseRcMode::Loops);
    assert_eq!(control, Value::int32(26));
    assert_eq!(control, value);
    if let (Some(before), Some(after)) = (before, after) {
        assert_eq!(before.reused, 0);
        assert_eq!(after.admitted, 1);
        assert_eq!(after.reused, 18);
        assert_eq!(after.last_drops, 1);
    }
}

#[test]
fn a_branch_can_expose_an_old_identity_or_observe_an_effect() {
    for body in [
        "let old; for(let i=0; i<5; i++){ if(i===2) old=s; s={...s,x:s.x+1} } return old.x===3 && old!==s",
        "let seen=0; let n={valueOf(){seen++;return 2}}; for(let i=0;i<n;i++){s={...s,x:s.x+1}} return seen===3 && s.x===3",
        "let n=0; while(n<3){ if(n===1) leak(s); s={...s,x:s.x+1}; n++ } return saved.x===2 && s.x===4",
    ] {
        let source = format!(
            "let saved; function leak(v) {{saved=v}} function f() {{ let s={{x:1}}; {body} }} f()"
        );
        for mode in [PreciseRcMode::Off, PreciseRcMode::Loops] {
            assert_eq!(run(&source, mode).0, Value::TRUE, "{body}");
        }
    }
}

#[test]
fn loop_reuse_never_elides_interrupt_polling() {
    use std::sync::atomic::Ordering;
    let source = UPDATE.replace("update(18)", "update(10000)");
    let image = compile_script_image(source.as_bytes(), "loop.js").unwrap();
    let mut rt =
        Runtime::with_config(RuntimeConfig::low_memory().with_precise_rc(PreciseRcMode::Loops))
            .unwrap();
    let entry = rt.load_image(&image).unwrap();
    let flag = rt.native_cx().interrupt_flag();
    flag.store(true, Ordering::Relaxed);
    let error = rt.run_script(entry).unwrap_err();
    assert_eq!(rt.display(error.0).unwrap(), "InternalError: interrupted");
    if let Some(stats) = rt.precise_rc_stats() {
        assert!((1..10000).contains(&stats.reused));
    }
    flag.store(false, Ordering::Relaxed);
    rt.native_cx().clear_interrupted();
    rt.run_gc();
    let image = compile_script_image(UPDATE.as_bytes(), "again.js").unwrap();
    let entry = rt.load_image(&image).unwrap();
    assert_eq!(rt.run_script(entry), Ok(Value::int32(26)));
}

#[test]
fn equal_instruction_offsets_in_different_functions_have_distinct_live_ranges() {
    // In once the first binding dies on assignment to the second. In twice
    // the matching bytecode offset has a second read of the original binding.
    let source = r#"
        function once(n) {let first = {n}; let second = first; return second.n}
        function twice(n) {let first = {n}; let second = first; return second.n + first.n}
        function run() {
            let total = 0;
            for (let i = 0; i < 4; i++) total += once(i) + twice(i);
            return total;
        }
        run()
    "#;
    let (value, stats) = run(source, PreciseRcMode::Loops);
    assert_eq!(value, Value::int32(18));
    if let Some(stats) = stats {
        assert_eq!(stats.admitted, 8);
        assert_eq!(stats.last_drops, 8);
    }
}

#[test]
fn a_repeated_site_rechecks_field_values_and_runtime_guards() {
    let source = r#"
        function f(values) {
            let total = 0;
            for (let i = 0; i < 4; i++) {
                let value = values[i];
                let s = {n: value};
                let a = s.n;
                total += typeof a === 'object' ? a.x : a;
            }
            return total;
        }
        f([1, {x: 2}, 3, 4])
    "#;
    let (value, stats) = run(source, PreciseRcMode::Loops);
    assert_eq!(value, Value::int32(10));
    if let Some(stats) = stats {
        assert_eq!(stats.admitted, 3);
    }
}

#[test]
fn unwinding_an_unfinished_literal_restores_the_callers_fetch_range() {
    let source = r#"
        function bad() {
            let s = {x: later, y: 1};
            let later = 42;
            return s;
        }
        function read(n) { let s = {x: n}; return s.x }
        function caller() {
            try { bad() }
            catch (error) { return read(error instanceof ReferenceError ? 42 : 0) }
        }
        caller()
    "#;
    for mode in [PreciseRcMode::Shadow, PreciseRcMode::Loops] {
        let (value, stats) = run(source, mode);
        assert_eq!(value, Value::int32(42));
        if let Some(stats) = stats {
            assert_eq!(stats.admitted, 1);
        }
    }
}
