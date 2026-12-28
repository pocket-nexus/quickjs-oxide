use super::*;
use crate::engine::api::core::{RuntimeConfig, Scope, parse_work};
use crate::engine::compiler::hir::outline::lifecycle;

fn stressed() -> (Runtime, Context) {
    let (runtime, context) = test_context();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    (runtime, context)
}

#[test]
fn uncalled_bodies_are_checked_before_any_script_side_effect() {
    for bad in [
        "let x; let x;",
        "if (",
        "const x;",
        "return /[/;",
        "return this.#notDeclared;",
        "'use strict'; delete x;",
        "function deep(a,a) { 'use strict'; }",
        "with ({}) {}",
    ] {
        let source = format!("globalThis.ran = 1; function ok(){{}}\nfunction unused(){{ {bad} }}");
        let errors = [false, true].map(|lazy| {
            let (runtime, context) = test_context();
            runtime.set_lazy_parsing(lazy);
            let Err(RuntimeError::Exception(Value::Object(ex))) =
                context.eval_with_filename(&source, "early.js")
            else {
                panic!("accepted {bad}");
            };
            assert_eq!(
                context.eval("typeof ran === 'undefined'").unwrap(),
                Value::Bool(true)
            );
            ["name", "message", "stack", "lineNumber", "columnNumber"].map(|key| {
                let value = context
                    .get_property(&ex, &runtime.intern_property_key(key).unwrap())
                    .unwrap();
                context.to_js_string(&value).unwrap().to_utf8_lossy()
            })
        });
        assert_eq!(errors[0], errors[1], "{bad}");
        assert_eq!(errors[1][0], "SyntaxError", "{bad}");
    }
}

#[test]
fn metadata_and_repeated_calls_only_materialize_the_requested_bodies() {
    let (runtime, context) = stressed();
    let source = "function cold(){ return 0; }\n\
        function make(n) { return function inc(x = 1) { return n += x; }; }\n\
        var a = make(39), b = make(9);";
    let before = parse_work();
    let (script, snap) = lifecycle::track(|| context.compile_with_filename(source, "fresh.js"));
    let script = script.unwrap();
    assert_eq!(snap.total_materialized_functions, 1); // root only
    let loaded = parse_work();
    assert_eq!(loaded.preparsed - before.preparsed, 3);
    assert_eq!(
        loaded.retained_source - before.retained_source,
        source.len()
    );
    assert_eq!(
        (loaded.full, loaded.generated),
        (before.full, before.generated)
    );
    context.execute(&script).unwrap();
    assert_eq!(parse_work().full - before.full, 1);
    runtime.run_gc().unwrap();
    assert_eq!(
        context
            .eval(
                "a.name == 'inc' && a.length == 0 && make.length == 1 && \
        a.toString() === 'function inc(x = 1) { return n += x; }' && cold.name == 'cold'"
            )
            .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(parse_work().full - before.full, 1);
    assert_eq!(context.eval("a.apply(null,[3])").unwrap(), Value::Int(42));
    let first = parse_work();
    assert_eq!(
        (first.full - before.full, first.generated - before.generated),
        (2, 2)
    );
    assert!(first.instruction_bytes > before.instruction_bytes);
    runtime.run_gc().unwrap();
    assert_eq!(
        context.eval("b() + a.call(null, 0)").unwrap(),
        Value::Int(52)
    );
    assert_eq!(
        context.eval("a.toString() === b.toString()").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(parse_work(), first);
    assert_eq!(context.eval("cold()").unwrap(), Value::Int(0));
    let done = parse_work();
    assert_eq!(
        done.preparsed_bytes - before.preparsed_bytes,
        done.full_bytes - before.full_bytes
    );
    assert_eq!(done.retained_source, before.retained_source);
}

#[test]
fn failed_install_keeps_children_and_can_retry_from_a_different_closure() {
    let (runtime, context) = stressed();
    context
        .eval(
            "function make(n) { return function body(x) { n += x; \
        return () => n + /foo/.test('foo'); }; } var a=make(10), b=make(40);",
        )
        .unwrap();
    let before = parse_work();
    lazy_parse::FAIL_INSTALL.set(true);
    let failed = context.eval("a(50)");
    assert!(
        matches!(
            failed,
            Err(RuntimeError::Exception(_)) | Err(RuntimeError::OutOfMemory)
        ),
        "{failed:?}"
    );
    assert!(!lazy_parse::FAIL_INSTALL.get());
    assert_eq!(parse_work().full, before.full + 1);
    runtime.run_gc().unwrap();
    assert_eq!(parse_work().retained_source, before.retained_source);
    context.eval("var result = b(1)").unwrap();
    let retried = parse_work();
    assert_eq!(retried.full, before.full + 2);
    runtime.run_gc().unwrap();
    assert_eq!(context.eval("result()").unwrap(), Value::Int(42));
    let complete = parse_work();
    assert_eq!(complete.full, retried.full + 1);
    // No part of the failed call ran. Both closures share the same code,
    // including the nested arrow, while their cells remain distinct.
    assert_eq!(context.eval("a(1)()").unwrap(), Value::Int(12));
    assert_eq!(context.eval("result()").unwrap(), Value::Int(42));
    assert_eq!(parse_work(), complete);
}

#[test]
fn direct_children_are_skipped_even_after_the_parent_scope_commits() {
    let (runtime, context) = stressed();
    let depth = 12;
    let mut body = "return n;".to_owned();
    for i in (1..depth).rev() {
        body = format!("return function f{i}(){{{body}}};");
    }
    let function = format!("function f0(n){{{body}}}");
    let before = parse_work();
    context.eval(&format!("{function} var next = f0;")).unwrap();
    assert_eq!(parse_work().preparsed - before.preparsed, depth);
    assert_eq!(
        parse_work().preparsed_bytes - before.preparsed_bytes,
        function.len()
    );
    for i in 1..=depth {
        runtime.run_gc().unwrap();
        context.eval("next = next(42)").unwrap();
        let work = parse_work();
        assert_eq!(work.full - before.full, i);
        assert_eq!(work.generated - before.generated, i);
        assert_eq!(work.preparsed - before.preparsed, depth);
    }
    assert_eq!(context.eval("next").unwrap(), Value::Int(42));
    assert_eq!(parse_work().full_bytes - before.full_bytes, function.len());
}

#[test]
fn lexical_tdz_strict_private_and_dynamic_source_semantics_match_eager() {
    for source in [
        "function cold(){} function f(){let x = 1; {function g(){return x} \
          try {g()} catch(e){return e.name} let x = 2;}} f()",
        "function f(a, b=()=>a){var a=30;return ()=>b()+a} f(12)()",
        "function f(){'use strict'; return function(){return this === undefined}} f()()",
        "function cold(){} class A { #x=40; read(v){ return ()=>this.#x+v; } } new A().read(2)()",
        "function cold(){} function C(x){this.n = new.target === C ? x : 0} new C(...[42]).n",
        "var tag=42; function cold(){} function f(tag){return eval('tag') + (0,eval)('tag')} f(1)",
        "eval('(function(x){return ()=>x+1})')(41)()",
        "new Function('x', 'return () => x + 1')(41)()",
        "function cold(){} function f(a){arguments[0]=42; return ()=>a} f(1)()",
        "function cold(){} var id = (x) => x; [42].map(id)[0]",
        "function cold(){} function* gen() { yield 42 } gen().next().value",
    ] {
        let results = [false, true].map(|enabled| {
            let (runtime, context) = stressed();
            runtime.set_lazy_parsing(enabled);
            let before = parse_work();
            let value = context
                .eval(source)
                .unwrap_or_else(|e| panic!("{source}: {e:?}"));
            if enabled {
                assert!(parse_work().full > before.full, "{source}");
            }
            context.to_js_string(&value).unwrap().to_utf8_lossy()
        });
        assert_eq!(results[0], results[1], "{source}");
    }
}

#[test]
fn module_bindings_and_import_meta_survive_link_and_gc() {
    let (runtime, context) = stressed();
    let before = parse_work();
    let script = context
        .compile_module_with_filename(
            "export let n = 39; export function make(){const meta=import.meta; \
         return () => meta === import.meta ? ++n : 0} globalThis.fn = make;",
            "lazy.mjs",
        )
        .unwrap();
    context.execute_module(&script).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(parse_work().full, before.full);
    runtime.run_gc().unwrap();
    context.eval("globalThis.read = fn()").unwrap();
    assert_eq!(parse_work().full, before.full + 1);
    runtime.run_gc().unwrap();
    assert_eq!(
        context.eval("read(); read(); read()").unwrap(),
        Value::Int(42)
    );
    assert_eq!(parse_work().full, before.full + 2);
    assert!(
        context
            .compile_module("export function unused(){let x; let x;}")
            .is_err()
    );
}

#[test]
fn a_host_reentry_can_compile_a_sibling_and_reenter_the_first_function() {
    let (_, context) = stressed();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "again", 0, |scope: &mut Scope<'_>| {
            scope.eval("second()")
        })
        .unwrap();
    let before = parse_work();
    assert_eq!(
        context
            .eval(
                "function first(n){return n?again():41} \
        function second(){return first(0)+1} first(1)"
            )
            .unwrap(),
        Value::Int(42)
    );
    assert_eq!(parse_work().full, before.full + 2);
}

#[test]
fn precise_stack_and_source_survive_late_entry() {
    let results = [true, false].map(|enabled| {
        let (runtime, context) = stressed();
        runtime.set_lazy_parsing(enabled);
        let source = format!(
            "/* {} */\r\nfunction spare(){{}}\nfunction boom(){{\n  throw new Error('雪');\n}}\n",
            "😀".repeat(180)
        );
        context.eval_with_filename(&source, "edge.js").unwrap();
        runtime.run_gc().unwrap();
        let value = context
            .eval(
                "var raw=boom.toString(); try{boom()}catch(e){ \
            [e.stack,raw,boom.toString(),boom.lineNumber,boom.columnNumber].join('|')}",
            )
            .unwrap();
        context.to_js_string(&value).unwrap().to_utf8_lossy()
    });
    assert_eq!(results[0], results[1]);
    assert!(results[0].contains("edge.js:4:"), "{}", results[0]);
}

#[test]
fn unused_sources_are_collectible_and_sparse_or_capped_sources_stay_eager() {
    let (runtime, context) = stressed();
    let source = "(function(){return () => 42;})";
    let before = parse_work();
    let value = context.eval(source).unwrap();
    runtime.run_gc().unwrap();
    assert_eq!(
        parse_work().retained_source,
        before.retained_source + source.len()
    );
    drop(value);
    runtime.run_gc().unwrap();
    assert_eq!(parse_work().retained_source, before.retained_source);
    for (config, debug, input) in [
        (
            RuntimeConfig::low_memory(),
            DebugInfoMode::Full,
            source.to_owned(),
        ),
        (
            RuntimeConfig::default(),
            DebugInfoMode::StripSource,
            source.to_owned(),
        ),
        (
            RuntimeConfig::default(),
            DebugInfoMode::Full,
            format!("/*{}*/{source}", "x".repeat(128 * 1024)),
        ),
    ] {
        let runtime = Runtime::try_with_config(config).unwrap();
        runtime.set_debug_info_mode(debug).unwrap();
        let before = parse_work();
        let _script = runtime.context().compile(&input).unwrap();
        assert_eq!(parse_work().full - before.full, 2);
        assert_eq!(parse_work().retained_source, before.retained_source);
    }
}

#[test]
fn cold_few_and_all_siblings_compile_once_per_template() {
    let (runtime, context) = test_context();
    let mut source = String::from("var fs = [");
    let count = 512;
    let mut bytes = 0;
    for i in 0..count {
        let body = format!("function add{i}(n){{return n+{i}}}");
        source.push_str(&body);
        source.push(',');
        bytes += body.len();
    }
    source.push_str("];");
    let before = parse_work();
    context.eval(&source).unwrap();
    let loaded = parse_work();
    assert_eq!(loaded.preparsed - before.preparsed, count);
    assert_eq!(loaded.preparsed_bytes - before.preparsed_bytes, bytes);
    assert_eq!(loaded.full, before.full);
    assert_eq!(loaded.instruction_bytes, before.instruction_bytes);
    for end in [8, count] {
        let driver = context
            .compile(&format!(
                "var sum=0;for (var i=0;i<{end};i++) sum+=fs[i](1);sum"
            ))
            .unwrap();
        let expected = Value::Int((end * (end + 1) / 2) as i32);
        runtime.run_gc().unwrap();
        assert_eq!(context.execute(&driver).unwrap(), expected);
        let work = parse_work();
        assert_eq!(work.full - before.full, end);
        assert_eq!(work.generated - before.generated, end);
        assert_eq!(work.preparsed, loaded.preparsed);
        assert!(work.instruction_bytes > loaded.instruction_bytes);
        assert_eq!(context.execute(&driver).unwrap(), expected);
        assert_eq!(parse_work(), work);
    }
    assert_eq!(parse_work().full_bytes - before.full_bytes, bytes);
    assert_eq!(parse_work().retained_source, before.retained_source);
}

#[test]
fn reject_invalid_construction_before_compilation_and_keep_new_target_live() {
    let (runtime, context) = stressed();
    context
        .eval("var f = () => 42; function C() { this.answer = new.target.value }")
        .unwrap();
    let before = parse_work();
    assert_eq!(
        context
            .eval("try { new f() } catch(e) { e instanceof TypeError }")
            .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(parse_work(), before);
    runtime.run_gc().unwrap();
    assert_eq!(
        context
            .eval("C.value=42; Reflect.construct(C, [], C).answer")
            .unwrap(),
        Value::Int(42)
    );
    assert_eq!(parse_work().full, before.full + 1);
    assert_eq!(context.eval("f()").unwrap(), Value::Int(42));
}

#[test]
fn deferred_async_and_surrogate_carriers_keep_their_lexical_context() {
    let (runtime, context) = stressed();
    let before = parse_work();
    context
        .eval(
            r#"
        var result;
        async function read(x) { result = await Promise.resolve(x()); }
        var f = (0,eval)("(function(){ return '" + String.fromCharCode(0xd800) + "'; })");
    "#,
        )
        .unwrap();
    runtime.run_gc().unwrap();
    assert_eq!(parse_work().full, before.full);
    assert_eq!(
        context
            .eval("f.toString().includes(String.fromCharCode(0xd800))")
            .unwrap(),
        Value::Bool(true)
    );
    context.eval("read(f)").unwrap();
    runtime.run_gc().unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(
        context.eval("result.charCodeAt(0)").unwrap(),
        Value::Int(0xd800)
    );
    assert_eq!(parse_work().full, before.full + 2);
}

#[test]
fn spilled_parent_layout_survives_a_delayed_child() {
    let (runtime, context) = stressed();
    let locals = (0..300)
        .map(|i| format!("v{i}={i}"))
        .collect::<Vec<_>>()
        .join(",");
    context.eval(&format!(
        "function make(x){{let {locals};return function read(){{return ++v299-v258+v0+x}}}} var read=make(0);"
    )).unwrap();
    let before = parse_work();
    runtime.run_gc().unwrap();
    assert_eq!(context.eval("read()").unwrap(), Value::Int(42));
    assert_eq!(context.eval("read()").unwrap(), Value::Int(43));
    assert_eq!(parse_work().full, before.full + 1);
}

#[test]
fn eval_and_function_check_early_but_defer_the_created_functions() {
    let (runtime, context) = stressed();
    for program in [
        "eval('function unused(){let x; let x;}')",
        "(0,eval)('function unused(){return /[/;}')",
        "Function('a','a',\"'use strict'; return a;\")",
    ] {
        let check = format!("try {{ {program}; false }} catch(e) {{ e instanceof SyntaxError }}");
        assert_eq!(
            context.eval(&check).unwrap(),
            Value::Bool(true),
            "{program}"
        );
    }
    // TARGET-DIRECT-EVAL-001 applies to both modes. Even the direct call
    // sees the global tag. The constructor also starts in the global realm.
    let before = parse_work();
    context
        .eval(
            r#"
        var tag=14;
        function make(tag) {
            return [eval('(function direct(){return tag})'),
                    (0,eval)('(function indirect(){return tag})'),
                    Function('return tag')];
        }
        var forms = make(0);
    "#,
        )
        .unwrap();
    let created = parse_work();
    assert_eq!(created.preparsed - before.preparsed, 4);
    assert_eq!(created.full - before.full, 1);
    runtime.run_gc().unwrap();
    for _ in 0..2 {
        assert_eq!(
            context
                .eval("forms[0]() + forms[1]() + forms[2]()")
                .unwrap(),
            Value::Int(42)
        );
        assert_eq!(parse_work().generated - before.generated, 4);
    }
}

#[test]
fn one_uncompiled_closure_pins_one_carrier_until_collection_or_first_call() {
    let (runtime, context) = test_context();
    let body = "a".repeat(2048);
    let mut source = String::from("var fs = [");
    for i in 0..512 {
        source.push_str(&format!("function f{i}(){{/*{body}*/return {i}}},"));
    }
    source.push_str("];var survivor=fs[511]; fs=null;");
    for release in ["survivor=null;", "survivor()"] {
        let before = parse_work();
        context.eval(&source).unwrap();
        runtime.run_gc().unwrap();
        assert_eq!(
            parse_work().retained_source - before.retained_source,
            source.len()
        );
        assert_eq!(parse_work().full, before.full);
        let value = context.eval(release).unwrap();
        runtime.run_gc().unwrap();
        assert_eq!(parse_work().retained_source, before.retained_source);
        if release == "survivor()" {
            assert_eq!(value, Value::Int(511));
            assert_eq!(parse_work().full, before.full + 1);
        } else {
            assert_eq!(parse_work().full, before.full);
        }
    }
}

#[test]
fn a_materialized_callee_reuses_the_same_body_and_template_after_collection() {
    let [eager, lazy] = [false, true].map(|enabled| {
        let (runtime, context) = stressed();
        runtime.set_lazy_parsing(enabled);
        let value = context
            .eval("function one(){return 1} function plus(x){return x + one()} one")
            .unwrap();
        let object = value.as_object().unwrap().slot.value.as_object().unwrap();
        let inspect = || {
            let inner = runtime.shared.inner.borrow();
            let heap = inner.core.heap();
            let template = heap.function_bytecode(object).unwrap();
            let id = heap.bytecode_unit(template);
            let body = inner
                .core
                .units()
                .get(id)
                .instructions()
                .collect::<Vec<_>>();
            (template, id, body)
        };
        let (template, _, original) = inspect();
        assert_eq!(original.is_empty(), enabled);
        assert_eq!(context.eval("plus(41)").unwrap(), Value::Int(42));
        let installed = inspect();
        assert_eq!(installed.0, template);
        assert!(!installed.2.is_empty());
        let ready = parse_work();
        runtime.run_gc().unwrap();
        assert_eq!(context.eval("plus(40) + one()").unwrap(), Value::Int(42));
        assert_eq!(inspect(), installed);
        assert_eq!(parse_work(), ready);
        installed
    });
    assert_eq!(lazy.2, eager.2);
    // In this standalone adapter the code owner differs even after first
    // entry. The exact same instructions can take different VM call paths.
    assert!(!eager.1.is_dynamic());
    assert!(lazy.1.is_dynamic());
    #[cfg(not(feature = "register-stress"))]
    {
        use oxide_core::bytecode::Opcode::{LoadInt, Return};
        let [load, ret] = lazy.2.as_slice() else {
            panic!("unexpected body: {:?}", lazy.2)
        };
        assert_eq!(
            (load.op, load.int(), ret.op, ret.a),
            (LoadInt, 1, Return, load.a)
        );
    }
}

#[test]
fn first_entry_preserves_a_distinct_new_target_and_a_temporary_receiver() {
    let (runtime, context) = stressed();
    context
        .eval(
            "function read(x) { return this.n + x; }
         function C(x) { this.n = new.target.n + x; }
         function other() { throw new Error('wrong constructor'); }",
        )
        .unwrap();
    runtime.run_gc().unwrap();
    let before = parse_work();
    assert_eq!(
        context.eval("read.call({n:40}, 2)").unwrap(),
        Value::Int(42)
    );
    assert_eq!(parse_work().full, before.full + 1);
    runtime.run_gc().unwrap();
    assert_eq!(
        context.eval("other.n=41; var created=Reflect.construct(C,[1],other); created instanceof other && created.n").unwrap(),
        Value::Int(42)
    );
    assert_eq!(parse_work().full, before.full + 2);
}
