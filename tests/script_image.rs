use oxide_core::bytecode::image::{ImageError, LoadError, ScriptImage};
use oxide_core::{Runtime, RuntimeOptions, Value};
use quickjs_oxide::engine::api::image::compile_script_image;

#[test]
fn image_relocates_literals_onto_a_fresh_host_and_runs_jobs() {
    let source = br#"
        let first;
        function tag(strings) {
            if (first === undefined) first = strings;
            if (first !== strings || !Object.isFrozen(strings.raw) || !Object.isFrozen(strings))
                throw "template identity or descriptors";
            return strings[0] === undefined && strings.raw[0] === "\\unicode";
        }
        function work(n) {
            try {
                if (!/a+/i.test("Aa")) throw 1;
                return () => n + hostInput + (1n << 65n === 36893488147419103232n ? 1 : 0);
            } catch (err) { return () => -1; }
        }
        function template() { return tag`\unicode`; }
        let computed = work(10);
        Promise.resolve().then(() => {
            globalThis.result = template() && template() && "\uD800".charCodeAt(0) === 55296
                && /return/.test(work.toString()) ? computed() : -2;
        });
    "#;
    let image = compile_script_image(source, "bundle.js").unwrap();
    assert_eq!(image, compile_script_image(source, "bundle.js").unwrap());

    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let scratch = compile_script_image(
        b"globalThis.unrelatedName = 'unrelated literal';",
        "other.js",
    )
    .unwrap();
    let scratch = runtime.load_image(&scratch).unwrap();
    runtime.run_script(scratch).unwrap();

    let cx = &mut runtime.native_cx();
    let global = cx.global_object();
    let receiver = Value::object(global);
    let input = cx.heap_mut().property_key("hostInput").unwrap();
    assert!(cx.set(global, input, Value::int32(31), receiver).unwrap());

    let script = ScriptImage::decode(&image)
        .unwrap()
        .instantiate(&mut runtime)
        .unwrap();
    runtime.run_script(script).unwrap();
    runtime.run_jobs().unwrap();
    let cx = &mut runtime.native_cx();
    let result = cx.heap_mut().property_key("result").unwrap();
    assert_eq!(
        cx.get(global, result, receiver).unwrap().as_int32(),
        Some(42)
    );
}

#[test]
fn image_preserves_interleaved_class_static_blocks_and_field_closures() {
    let source = br#"
        const log = [];
        let outer = 10;
        class C {
            static { log.push("s1"); }
            static f = () => (log.push("f"), outer + 32);
            static { log.push("s2:" + C.f()); outer += 5; }
            static g = function(k) { log.push("g"); return k + outer; };
            static Inner = class {
                static { log.push("is"); }
                static h = () => 7;
            };
        }
        globalThis.res = C.f() + C.g(1) + C.Inner.h();
        globalThis.trace = log.join(",");
    "#;
    let image = compile_script_image(source, "static_blocks.js").unwrap();
    assert_eq!(
        image,
        compile_script_image(source, "static_blocks.js").unwrap()
    );

    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = ScriptImage::decode(&image)
        .unwrap()
        .instantiate(&mut runtime)
        .unwrap();
    runtime.run_script(script).unwrap();
    let cx = &mut runtime.native_cx();
    let global = cx.global_object();
    let receiver = Value::object(global);
    let res_key = cx.heap_mut().property_key("res").unwrap();
    // C.f() in s2 = 42, then outer=15 -> C.f()=47, C.g(1)=16, C.Inner.h()=7 -> 70
    assert_eq!(
        cx.get(global, res_key, receiver).unwrap().as_int32(),
        Some(70)
    );
    let trace_key = cx.heap_mut().property_key("trace").unwrap();
    let trace = cx.get(global, trace_key, receiver).unwrap();
    assert_eq!(
        cx.heap().string_text(trace.as_string().unwrap()),
        "s1,f,s2:42,is,f,g"
    );
}

#[test]
fn rejects_corrupt_or_incompatible_images_before_publication() {
    let image = compile_script_image(b"globalThis.flag = 1;", "bundle.js").unwrap();
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    for end in 0..image.len() {
        assert!(matches!(
            runtime.load_image(&image[..end]),
            Err(LoadError::Rejected(_))
        ));
    }
    for index in 0..image.len() {
        let mut corrupt = image.clone();
        corrupt[index] ^= 1;
        assert!(matches!(
            runtime.load_image(&corrupt),
            Err(LoadError::Rejected(_))
        ));
    }
    assert_eq!(&image[..6], b"OXBC\x07\x00");
    let mut old = image;
    old[4] = 6;
    assert!(matches!(
        runtime.load_image(&old),
        Err(LoadError::Rejected(ImageError::Version(6)))
    ));
    assert!(runtime.code().is_empty());
}

#[test]
fn execution_failure_occurs_after_successful_admission() {
    let image = compile_script_image(b"globalThis.ran = 1; throw 42;", "bundle.js").unwrap();
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = runtime.load_image(&image).unwrap();
    assert_eq!(
        runtime.run_script(script).unwrap_err().0.as_int32(),
        Some(42)
    );
    let cx = &mut runtime.native_cx();
    let object = cx.global_object();
    let ran = cx.heap_mut().property_key("ran").unwrap();
    assert_eq!(
        cx.get(object, ran, Value::object(object))
            .unwrap()
            .as_int32(),
        Some(1)
    );
}

#[test]
fn a_checked_move_relocates_its_key_and_preserves_the_fault_position() {
    use quickjs_oxide::engine::api::image::compile_script_for_runtime;

    let source = br#"function work(early) {
        if (early.value) return limit;
        let limit = 5;
        var n = 0;
        while (n < limit) { n++; }
        return n;
    }
    if (work(false) !== 5) throw 1;
    work({value: true});"#;
    let image = compile_script_image(source, "checked.js").unwrap();
    let mut direct = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = compile_script_for_runtime(&mut direct, source, "checked.js").unwrap();
    let err = direct.run_script(script).unwrap_err();
    let expected = direct.thrown_summary(err.0).unwrap();
    assert!(expected.message.as_deref().unwrap().contains("limit"));
    assert!(
        expected
            .stack
            .as_deref()
            .unwrap()
            .contains("checked.js:2:18"),
        "{:?}",
        expected.stack
    );

    let mut loaded = Runtime::new(RuntimeOptions::default()).unwrap();
    loaded
        .heap_mut()
        .intern_pinned("different atom order")
        .unwrap();
    let script = loaded.load_image(&image).unwrap();
    assert_eq!(
        oxide_core::bytecode::image::encode_script(&loaded, script).unwrap(),
        image
    );
    let err = loaded.run_script(script).unwrap_err();
    let actual = loaded.thrown_summary(err.0).unwrap();
    assert_eq!(actual.message, expected.message);
    assert_eq!(actual.stack, expected.stack);
}

#[test]
fn numeric_operations_round_trip_and_a_late_coercion_keeps_its_pc() {
    use quickjs_oxide::engine::api::image::compile_script_for_runtime;

    let source = br#"function chain(a, b, c, d, e) {
        return (d + c * (a + b))
            * e;
    }
    function mask(x) { return (x + 1) | 0; }
    if (mask(2147483647) !== -2147483648 || chain(1.5, 0, 2, 1, 5) !== 20) throw 1;
    chain(1.5, 0, 2, 1, Symbol());"#;
    let image = compile_script_image(source, "numeric.js").unwrap();
    let mut direct = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = compile_script_for_runtime(&mut direct, source, "numeric.js").unwrap();
    let err = direct.run_script(script).unwrap_err();
    let expected = direct.thrown_summary(err.0).unwrap().stack.unwrap();
    assert!(expected.contains("numeric.js:3:"), "{expected}");

    let mut loaded = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = loaded.load_image(&image).unwrap();
    let encoded = oxide_core::bytecode::image::encode_script(&loaded, script).unwrap();
    assert_eq!(encoded, image);
    let err = loaded.run_script(script).unwrap_err();
    assert_eq!(
        loaded.thrown_summary(err.0).unwrap().stack.unwrap(),
        expected
    );
}

#[test]
fn compact_positions_preserve_the_source_backtrace() {
    use quickjs_oxide::engine::api::image::compile_script_for_runtime;

    let source = br#"
      function outer() {
          const action = () => {
              throw new Error("position");
          };
          return action();
      }
      outer();
    "#;
    let image = compile_script_image(source, "bundle.js").unwrap();
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = runtime.load_image(&image).unwrap();
    let error = runtime.run_script(script).unwrap_err();
    let image_trace = runtime.thrown_summary(error.0).unwrap().stack.unwrap();

    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = compile_script_for_runtime(&mut runtime, source, "bundle.js").unwrap();
    let error = runtime.run_script(script).unwrap_err();
    let source_trace = runtime.thrown_summary(error.0).unwrap().stack.unwrap();
    assert!(image_trace.contains("bundle.js:4"));
    assert_eq!(image_trace, source_trace);
}

fn run_in(runtime: &mut Runtime, bytes: &[u8]) -> Value {
    let script = runtime.load_image(bytes).unwrap();
    runtime.run_script(script).unwrap()
}

#[test]
fn no_compile_host_keeps_non_string_eval_and_rejects_dynamic_source() {
    // Coercion and exceptions from constructor arguments still precede
    // the request for a compiler. Dynamic import reports through its job.
    let image = compile_script_image(
        br#"
        const expected = 'InternalError: unsupported: eval';
        let caught = 0;
        for (const make of [eval, Function, (async function(){}).constructor,
            (function*(){}).constructor, (async function*(){}).constructor]) {
            try { make('return 1') }
            catch (e) { if (String(e) === expected) caught++ }
        }
        try { Function({toString() { throw 5 }}); } catch (e) { caught += e; }
        const obj = {};
        if (eval(obj) !== obj || caught !== 10) throw caught;
        import('./missing.js').catch(e => { globalThis.rejection = String(e); });
        42;
    "#,
        "dynamic.js",
    )
    .unwrap();
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    assert_eq!(run_in(&mut rt, &image).as_int32(), Some(42));
    assert!(rt.has_pending_jobs());
    rt.run_jobs().unwrap();
    let check = compile_script_image(
        b"rejection === 'InternalError: unsupported: modules'",
        "after.js",
    )
    .unwrap();
    assert_eq!(run_in(&mut rt, &check), Value::TRUE);
}

#[test]
fn the_host_may_still_supply_dynamic_compilation() {
    use quickjs_oxide::engine::api::image::install_dynamic_compiler;
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    install_dynamic_compiler(&mut rt);
    let image = compile_script_image(b"eval('40') + Function('return 2')()", "dynamic.js").unwrap();
    assert_eq!(run_in(&mut rt, &image).as_int32(), Some(42));
}

#[test]
fn low_memory_reserves_only_the_image_functions_that_run() {
    use oxide_core::RuntimeConfig;
    let image = compile_script_image(
        br#"
        function unused(o) { return o.one + o.two }
        function read(o) { return o.answer }
        const obj = {answer: 21};
        read(obj) + read(obj)
        "#,
        "cold.js",
    )
    .unwrap();
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    let script = rt.load_image(&image).unwrap();
    let held = rt.hold(Value::object(script));
    let total: usize = rt.code().units().map(|(_, u)| u.ic_count as usize).sum();
    assert!(total > 2);
    let loaded = rt.memory_report();
    assert_eq!(loaded.ic_entries, 0);
    assert_eq!(loaded.ic_deferred, total);
    assert_eq!(loaded.ic_bytes, 0);
    assert_eq!(loaded.code.borrowed_instruction_bytes, 0);
    assert!(
        loaded.code.static_metadata_bytes
            > loaded.code.static_units * size_of::<oxide_core::CodeUnit>()
    );
    assert_eq!(rt.heap().ics().bytes(), 0);
    assert!(rt.code().units().all(|(_, u)| u.ic_base().is_none()));
    if let Some(report) = rt.ic_report(5) {
        assert!(report.contains("0 entries"));
    }
    rt.run_gc();
    assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
    rt.release(held);
    let after = rt.memory_report();
    assert_eq!(after.ic_entries, total - 2);
    assert_eq!(after.ic_deferred, 2);
    assert_eq!(after.ic_bytes, rt.heap().ics().bytes());
    assert!(after.ic_bytes > 0 && after.ic_bytes <= after.table_bytes);
    assert_eq!(
        loaded.code.static_metadata_bytes,
        after.code.static_metadata_bytes
    );
    assert_eq!(after.reserved_bytes(), rt.heap().bytes());
    for (_, unit) in rt.code().units() {
        match &*unit.debug_name {
            "unused" => assert!(unit.ic_base().is_none()),
            "read" => assert!(
                rt.heap()
                    .ics()
                    .entry(unit.ic_base().unwrap() as usize)
                    .is_filled()
            ),
            _ => assert!(unit.ic_base().is_some()),
        }
    }
    rt.run_gc();
    rt.heap_mut().verify();
    assert_eq!(rt.memory_report().ic_entries, after.ic_entries);
    let _ = rt.ic_report(5);

    // Eager image loading still admits the full allocation before returning.
    let mut eager = Runtime::new(RuntimeOptions::default()).unwrap();
    eager.load_image(&image).unwrap();
    assert_eq!(eager.memory_report().ic_entries, total);
    assert_eq!(eager.memory_report().ic_deferred, 0);
    assert!(eager.code().units().all(|(_, u)| u.ic_base().is_some()));
}

#[test]
fn deferred_ranges_survive_reentry_suspension_and_dynamic_collection() {
    use oxide_core::RuntimeConfig;
    use quickjs_oxide::engine::api::image::install_dynamic_compiler;
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    install_dynamic_compiler(&mut rt);
    let image = compile_script_image(
        br#"
        function C(n) { this.value = n; this.ok = new.target === C }
        function* gen(o) { yield o.value; return o.value + 1 }
        function read(o) { return o.value }
        function twice(o) { return read(o) + read(o) }
        const obj = new C(20);
        // The eval's sites can be returned before the other units enter.
        eval("globalThis; globalThis; globalThis");
        const it = gen(obj);
        const first = it.next().value;
        (function finish() {
            const next = it.next().value;
            return obj.ok && twice.apply(null, [obj]) === 40 ? first + next + 1 : -1
        })
        "#,
        "suspend.js",
    )
    .unwrap();
    let finish = run_in(&mut rt, &image);
    let held = rt.hold(finish);
    rt.run_gc();
    assert_eq!(rt.memory_report().code.dynamic_units, 0);
    assert_eq!(rt.call(finish, Value::UNDEFINED, &[]), Ok(Value::int32(42)));
    rt.run_gc();
    rt.heap_mut().verify();
    let report = rt.memory_report();
    assert_eq!(
        report.ic_entries - report.ic_free,
        rt.code()
            .units()
            .map(|(_, unit)| unit.ic_count as usize)
            .sum::<usize>()
    );
    rt.release(held);
}

#[test]
fn a_failed_first_entry_keeps_the_cache_range_retryable() {
    use oxide_core::{Intrinsic, RuntimeConfig, Throw};
    let source = format!("(function read(o) {{ {} return 42 }})", "o.x;".repeat(220));
    let image = compile_script_image(source.as_bytes(), "capped.js").unwrap();
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    let function = run_in(&mut rt, &image);
    let held = rt.hold(function);
    rt.run_gc();
    let before = rt.memory_report();
    let arg = Value::object(rt.global_object());
    let oom = Throw(Value::object(rt.intrinsic(Intrinsic::OutOfMemoryError)));
    rt.heap_mut().gc_mut().limits.max_bytes = before.reserved_bytes() + 1024;
    for _ in 0..3 {
        assert_eq!(rt.call(function, Value::UNDEFINED, &[arg]), Err(oom));
        assert_eq!(rt.memory_report().ic_entries, before.ic_entries);
        assert_eq!(rt.heap().ics().bytes(), 0);
        assert!(rt.heap().bytes() <= before.reserved_bytes() + 1024);
        rt.heap_mut().verify();
    }
    rt.heap_mut().gc_mut().limits.max_bytes = usize::MAX;
    for _ in 0..2 {
        rt.run_gc();
        assert_eq!(
            rt.call(rt.held(held), Value::UNDEFINED, &[arg]),
            Ok(Value::int32(42))
        );
        assert_eq!(rt.memory_report().ic_entries, before.ic_entries + 220);
        assert_eq!(rt.memory_report().reserved_bytes(), rt.heap().bytes());
    }
    rt.release(held);
}

#[test]
fn failed_loads_publish_nothing_and_the_same_runtime_can_retry() {
    use oxide_core::{HeapError, RuntimeConfig};
    let mut rt =
        Runtime::with_config(RuntimeConfig::low_memory().with_lazy_image_caches(false)).unwrap();
    let small = compile_script_image(b"() => 42", "live.js").unwrap();
    let original = run_in(&mut rt, &small);
    let handle = rt.hold(original);
    rt.heap_mut().collect();
    let before = rt.memory_report();
    // One failure while interning and one late failure while making room
    // for caches, after a complete closure tree has been staged.
    let large = format!(
        "function entry() {{return '{}'}} entry()",
        "z".repeat(65536)
    );
    let sites = format!(
        "function child(x) {{ {} return 42 }} child({{}})",
        "x.prop;".repeat(220)
    );
    for source in [large, sites] {
        let image = compile_script_image(source.as_bytes(), "too-big.js").unwrap();
        rt.heap_mut().gc_mut().limits.max_bytes = before.reserved_bytes() + 2048;
        for _ in 0..3 {
            assert_eq!(
                rt.load_image(&image),
                Err(LoadError::Heap(HeapError::OutOfMemory))
            );
            rt.heap_mut().collect();
            let after = rt.memory_report();
            assert_eq!(after.code.static_units, before.code.static_units);
            assert_eq!(after.ic_entries, before.ic_entries);
            assert_eq!(after.pinned_atoms, before.pinned_atoms);
            assert_eq!(after.bytecode.live, before.bytecode.live);
            assert_eq!(after.strings.live, before.strings.live);
            assert_eq!(
                rt.call(rt.held(handle), Value::UNDEFINED, &[])
                    .unwrap()
                    .as_int32(),
                Some(42)
            );
        }
    }
    rt.heap_mut().gc_mut().limits.max_bytes = usize::MAX;
    rt.release(handle);
    assert_eq!(
        run_in(&mut rt, &compile_script_image(b"40+2", "retry.js").unwrap()).as_int32(),
        Some(42)
    );
}

#[test]
fn strips_only_the_requested_debug_data_and_preserves_primitive_bits() {
    use quickjs_oxide::engine::api::image::{DebugInfoMode, compile_script_image_with_debug};
    for mode in [
        DebugInfoMode::Full,
        DebugInfoMode::StripSource,
        DebugInfoMode::StripDebug,
    ] {
        let image = compile_script_image_with_debug(
            br#"
            function f(v) { return v + 1.25; }
            if (!Object.is(-0, -0.0) || 1 / -0 !== -Infinity || f(0.75) !== 2) throw 1;
            if (-0x10000000000000000000000000n >= -2n || 0n !== BigInt(0)) throw 2;
            if ('\u4e2d\udbff'.charCodeAt(1) !== 0xdbff) throw 3;
            42;
        "#,
            "strip.js",
            mode,
        )
        .unwrap();
        let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
        assert_eq!(run_in(&mut rt, &image).as_int32(), Some(42));
        let report = rt.memory_report().code;
        assert_eq!(report.source_bytes != 0, mode == DebugInfoMode::Full);
        assert_eq!(
            report.position_bytes != 0,
            mode != DebugInfoMode::StripDebug
        );
    }
}

#[test]
fn stripped_code_only_keeps_the_tables_it_needs() {
    use oxide_core::bytecode::image::encode_script;
    use quickjs_oxide::engine::api::image::{DebugInfoMode, compile_script_image_with_debug};

    let image = compile_script_image_with_debug(
        br#"
            function plain(o) { return o.value; }
            function guarded() { try { throw 40; } catch (e) { return e; } }
            function direct() { return eval(2); }
            plain({ value: guarded() }) + direct();
        "#,
        "compact.js",
        DebugInfoMode::StripDebug,
    )
    .unwrap();
    let mut rt = Runtime::with_config(oxide_core::RuntimeConfig::low_memory()).unwrap();
    let entry = rt.load_image(&image).unwrap();
    let named = |name: &str| {
        rt.code()
            .units()
            .map(|(_, u)| u)
            .find(|u| &*u.debug_name == name)
            .unwrap()
    };
    assert!(named("plain").metadata().is_none());
    assert!(!named("guarded").handlers().is_empty());
    assert_eq!(named("direct").direct_eval_sites().len(), 1);
    assert_eq!(encode_script(&rt, entry).unwrap(), image);
    assert_eq!(rt.run_script(entry).unwrap().as_int32(), Some(42));
    assert_eq!(encode_script(&rt, entry).unwrap(), image);
}

#[test]
fn one_image_relocates_in_two_realms_with_distinct_keys_and_children() {
    let source = br#"
        class Boxed { #n = 1; read() { return this.#n } }
        function outer(n) {
            return a => b => n + a + b + new Boxed().read();
        }
        const table = { 42: 'ok', named: outer(34)(3) };
        table[42] === 'ok' ? table.named(4) : 0;
    "#;
    let image = compile_script_image(source, "children.js").unwrap();
    for n in 0..3 {
        let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
        for i in 0..n {
            let preload =
                format!("function other{i}() {{ return {{ unique{i}: 'seed{i}' }} }} other{i}();");
            run_in(
                &mut rt,
                &compile_script_image(preload.as_bytes(), "seed.js").unwrap(),
            );
        }
        let entry = rt.load_image(&image.clone()).unwrap();
        let held = rt.hold(Value::object(entry));
        rt.heap_mut().collect();
        assert_eq!(rt.run_script(entry).unwrap().as_int32(), Some(42));
        rt.release(held);
    }
}

#[test]
fn a_fresh_image_extends_the_permanent_atom_prefix_without_a_root_per_key() {
    let mut rt = Runtime::with_config(oxide_core::RuntimeConfig::low_memory()).unwrap();
    let before = rt.memory_report();
    let fields = (0..128)
        .map(|i| format!("field{i}: {i},"))
        .collect::<String>();
    let source = format!("({{{fields}}}).field42");
    let image = compile_script_image(source.as_bytes(), "keys.js").unwrap();
    let script = rt.load_image(&image).unwrap();
    let loaded = rt.memory_report();
    assert!(loaded.pinned_atoms >= before.pinned_atoms + 128);
    assert_eq!(loaded.roots_and_jobs_bytes, before.roots_and_jobs_bytes);
    assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
    rt.run_gc();
    rt.heap_mut().verify();
}

#[test]
fn compact_loading_releases_staging_roots_but_keeps_the_hosts_roots() {
    let mut rt = Runtime::with_config(oxide_core::RuntimeConfig::low_memory()).unwrap();
    let host = Value::object(rt.new_object().unwrap());
    let roots = rt.heap_mut().roots();
    let mark = roots.mark();
    roots.push(host);
    let mut previous = None;
    // Only the literal pool grows. All permanent names are identical.
    for count in [1, 256] {
        let literals = (0..count)
            .map(|i| format!("'literal{i}',"))
            .collect::<String>();
        let source = format!("[{literals} 42][{count}]");
        let image = compile_script_image(source.as_bytes(), "literals.js").unwrap();
        let entry = rt.load_image(&image).unwrap();
        let report = rt.memory_report();
        if let Some(bytes) = previous {
            assert_eq!(report.roots_and_jobs_bytes, bytes);
        }
        previous = Some(report.roots_and_jobs_bytes);
        rt.heap_mut().roots().push(Value::object(entry));
        rt.run_gc();
        assert!(rt.heap().is_live(host));
        assert_eq!(rt.run_script(entry), Ok(Value::int32(42)));
        rt.heap_mut().roots().pop_one();
    }
    rt.heap_mut().roots().truncate(mark);
}

#[test]
fn literal_only_strings_survive_gc_without_permanent_key_pins() {
    let a = compile_script_image(
        "function read() { return ['only-as-data', '只作数据', 'sameKey'] } read".as_bytes(),
        "strings.js",
    )
    .unwrap();
    let b =
        compile_script_image(b"function read() { return [1, 2, 3] } read", "strings.js").unwrap();
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    let mut comparison = Runtime::new(RuntimeOptions::default()).unwrap();
    let closure = run_in(&mut rt, &a);
    run_in(&mut comparison, &b);
    let root = rt.hold(closure);
    rt.heap_mut().collect();
    assert_eq!(
        rt.memory_report().pinned_atoms,
        comparison.memory_report().pinned_atoms
    );
    assert_eq!(rt.memory_report().atoms, comparison.memory_report().atoms);
    let check = compile_script_image(
        r#"
        const [x, y, k] = read();
        const obj = {sameKey: 42};
        const m = new Map([['only-as-data', 1], ['只作数据', 2]]);
        m.get(x) + m.get(y) === 3 && obj[k] === 42 && k === 'sameKey';
        "#
        .as_bytes(),
        "read.js",
    )
    .unwrap();
    assert_eq!(run_in(&mut rt, &check), Value::TRUE);
    rt.release(root);
}

#[cfg(feature = "static-code")]
mod firmware {
    use super::*;
    use oxide_core::bytecode::image::{StaticImage, encode_script, encode_static_script};
    use quickjs_oxide::engine::api::image::compile_script_for_runtime;

    fn compile(source: &[u8]) -> StaticImage {
        let mut compiler = Runtime::new(RuntimeOptions::default()).unwrap();
        let fun = compile_script_for_runtime(&mut compiler, source, "firmware.js").unwrap();
        let data = encode_static_script(&compiler, fun).unwrap();
        StaticImage {
            metadata: data.metadata.leak(),
            instructions: data.instructions.leak(),
        }
    }

    #[test]
    fn one_static_stream_serves_two_live_runtimes_and_round_trips() {
        let source = br#"
            function build(n) {
                class Counter {
                    #x = n;
                    add(y) { this.#x += y; return this.#x }
                }
                const target = { a: new Counter() };
                return () => target.a.add(1);
            }
            const tick = build(40);
            tick;
        "#;
        let image = compile(source);
        let compact = compile_script_image(source, "firmware.js").unwrap();
        let original = image.instructions.to_vec();
        let mut left = Runtime::new(RuntimeOptions::default()).unwrap();
        let mut right = Runtime::with_config(oxide_core::RuntimeConfig::low_memory()).unwrap();
        run_in(
            &mut right,
            &compile_script_image(
                b"function earlier() { return { earlierKey: 'other atom' } } earlier();",
                "preload.js",
            )
            .unwrap(),
        );
        let load = |rt: &mut Runtime, deferred: bool| {
            let first = rt.code().len();
            let initial = rt.memory_report().ic_entries;
            let script = rt.load_static_image(image).unwrap();
            let sites: usize = rt
                .code()
                .units()
                .skip(first)
                .map(|(_, u)| u.ic_count as usize)
                .sum();
            assert!(sites > 0);
            assert_eq!(
                rt.memory_report().ic_entries,
                initial + if deferred { 0 } else { sites }
            );
            let mut remaining = image.instructions;
            for (_, unit) in rt.code().units().skip(first) {
                let (expected, tail) = remaining.split_at(unit.code.len());
                assert!(std::ptr::eq(unit.code.borrowed().unwrap(), expected));
                remaining = tail;
            }
            assert!(remaining.is_empty());
            assert_eq!(
                rt.code().borrowed_instruction_bytes(),
                size_of_val(image.instructions)
            );
            assert_eq!(
                rt.memory_report().code.borrowed_instruction_bytes,
                size_of_val(image.instructions)
            );
            assert_eq!(encode_script(rt, script).unwrap(), compact);
            let result = rt.run_script(script).unwrap();
            rt.hold(result)
        };
        let first = load(&mut left, false);
        let second = load(&mut right, true);
        for (rt, handle, start) in [(&mut left, first, 41), (&mut right, second, 41)] {
            for n in start..start + 10 {
                rt.heap_mut().collect();
                assert_eq!(
                    rt.call(rt.held(handle), Value::UNDEFINED, &[])
                        .unwrap()
                        .as_int32(),
                    Some(n)
                );
            }
            rt.release(handle);
            assert_eq!(
                rt.code().borrowed_instruction_bytes(),
                size_of_val(image.instructions)
            );
        }
        assert_eq!(image.instructions, original);
    }

    #[test]
    fn firmware_borrows_latin1_keys_and_literals_but_compact_images_own_them() {
        use oxide_core::heap::string::{Latin1, StringRepr};
        let source = "({firmwareKey: 'café'}).firmwareKey".as_bytes();
        let image = compile(source);
        let compact = compile_script_image(source, "firmware.js").unwrap();
        for firmware in [true, false] {
            let mut rt = Runtime::with_config(oxide_core::RuntimeConfig::low_memory()).unwrap();
            let script = if firmware {
                rt.load_static_image(image).unwrap()
            } else {
                rt.load_image(&compact).unwrap()
            };
            assert_eq!(encode_script(&rt, script).unwrap(), compact);
            let value = rt.run_script(script).unwrap();
            let handle = rt.hold(value);
            rt.run_gc();
            let name = rt.heap_mut().intern("firmwareKey").unwrap();
            let literal = value.as_string().unwrap();
            assert_eq!(rt.heap().string_text(literal), "café");
            for id in [name, literal] {
                match rt.heap().string(id).repr() {
                    StringRepr::OneByte(Latin1::Static(bytes)) => {
                        assert!(firmware);
                        assert!(image.metadata.as_ptr_range().contains(&bytes.as_ptr()));
                    }
                    StringRepr::OneByte(Latin1::Owned(_)) => assert!(!firmware),
                    _ => panic!("Latin-1 text"),
                }
            }
            assert_eq!(rt.memory_report().reserved_bytes(), rt.heap().bytes());
            rt.release(handle);
        }
    }

    #[test]
    fn mixed_or_corrupt_sections_are_rejected_before_publication() {
        let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
        let image = compile(b"let obj = {answer: 42}; obj.answer");
        assert_eq!(
            rt.load_image(image.metadata),
            Err(LoadError::Rejected(ImageError::Format))
        );
        let mut changed = image.instructions.to_vec();
        changed[0].imm ^= 1;
        for instructions in [
            &image.instructions[..image.instructions.len() - 1],
            changed.leak(),
            compile(b"21 * 2").instructions,
        ] {
            let bad = StaticImage {
                instructions,
                ..image
            };
            assert_eq!(
                rt.load_static_image(bad),
                Err(LoadError::Rejected(ImageError::Checksum))
            );
        }
        assert!(rt.code().is_empty());
        assert_eq!(rt.code().borrowed_instruction_bytes(), 0);
    }

    #[test]
    fn failed_link_does_not_publish_borrowed_code_or_keys() {
        use oxide_core::HeapError;
        let mut rt = Runtime::with_config(
            oxide_core::RuntimeConfig::low_memory().with_lazy_image_caches(false),
        )
        .unwrap();
        let source = format!(
            "function read(x) {{ {} return 42; }} read({{}})",
            "x.unseen;".repeat(220)
        );
        let image = compile(source.as_bytes());
        let before = rt.memory_report();
        rt.heap_mut().gc_mut().limits.max_bytes = before.reserved_bytes() + 2048;
        assert_eq!(
            rt.load_static_image(image),
            Err(LoadError::Heap(HeapError::OutOfMemory))
        );
        rt.heap_mut().collect();
        assert_eq!(rt.memory_report().pinned_atoms, before.pinned_atoms);
        assert_eq!(rt.code().borrowed_instruction_bytes(), 0);
        assert!(rt.code().is_empty());
        rt.heap_mut().gc_mut().limits.max_bytes = usize::MAX;
        let script = image.decode().unwrap().instantiate(&mut rt).unwrap();
        assert_eq!(rt.run_script(script).unwrap().as_int32(), Some(42));
        assert_eq!(
            rt.code().borrowed_instruction_bytes(),
            size_of_val(image.instructions)
        );
    }
}
