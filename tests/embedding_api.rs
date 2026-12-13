//! The embedding API: every method through the public surface.

use std::cell::RefCell;
use std::rc::Rc;

use quickjs_oxide::engine::api::core::{
    AccessorValue, CompleteOrdinaryPropertyDescriptor, Context, CoreValue, DescriptorField,
    GcPolicy, HeapLimits, Host, JsBigInt, JsString, ModuleImportAttributes, ModuleLoader,
    ModuleScope, ModuleSource, NativeErrorKind, OrdinaryPropertyDescriptor, PendingJobOutcome,
    PromiseState, QjsHelpers, RejectionEvent, Runtime, RuntimeError, RuntimeOptions, Stream, Value,
    WellKnownSymbol,
};

fn runtime() -> (Runtime, Context) {
    let runtime = Runtime::new();
    let context = runtime.context();
    (runtime, context)
}

/// The printed value `result` threw.
fn thrown<T: std::fmt::Debug>(context: &Context, result: Result<T, RuntimeError>) -> String {
    match result {
        Err(RuntimeError::Exception(exception)) => {
            context.runtime().print_value(&exception).unwrap()
        }
        other => panic!("not an exception: {other:?}"),
    }
}

#[test]
fn eval_returns_completion_values_of_every_kind() {
    let (_, context) = runtime();
    assert_eq!(context.eval("1 + 2").unwrap(), Value::Int(3));
    assert_eq!(context.eval("0.5").unwrap(), Value::Float(0.5));
    assert_eq!(
        context.eval("'a' + 'b'").unwrap(),
        Value::String(JsString::from_static("ab"))
    );
    assert_eq!(context.eval("true").unwrap(), Value::Bool(true));
    assert_eq!(context.eval("null").unwrap(), Value::Null);
    assert_eq!(context.eval("void 0").unwrap(), Value::Undefined);
    assert_eq!(
        context.eval("2n ** 70n").unwrap(),
        Value::BigInt(JsBigInt::parse_js_string("1180591620717411303424").unwrap())
    );
    assert!(matches!(
        context.eval("Symbol('s')").unwrap(),
        Value::Symbol(_)
    ));
    assert!(matches!(context.eval("({})").unwrap(), Value::Object(_)));
    // Declarations persist between scripts of the one realm.
    context.eval("var x = 41; let y = 1;").unwrap();
    assert_eq!(context.eval("x + y").unwrap(), Value::Int(42));
}

#[test]
fn errors_carry_the_thrown_value() {
    let (_, context) = runtime();
    let result = context.eval("null.x");
    assert!(
        thrown(&context, result)
            .starts_with("TypeError: cannot read property 'x' of null\n    at <eval> (<input>")
    );
    // The value is the thrown one, whatever its type.
    assert_eq!(
        context.eval("throw 7"),
        Err(RuntimeError::Exception(Value::Int(7)))
    );
    // A syntax error is thrown with its location, as `JS_Eval` throws it.
    let result = context.eval_with_filename("var x = ;", "f.js");
    assert_eq!(
        thrown(&context, result),
        "SyntaxError: unexpected token in expression: ';'\n    at f.js:1:9"
    );
    // A dropped feature (`with`) is an early SyntaxError.
    let result = context.eval("with ({}) {}");
    assert!(thrown(&context, result).starts_with("SyntaxError: with statements are not supported"));
}

#[test]
fn one_realm_per_runtime() {
    let runtime = Runtime::new();
    let first = runtime.new_context().unwrap();
    let second = Context::new(&runtime);
    first.eval("var shared = 7").unwrap();
    assert_eq!(second.eval("shared").unwrap(), Value::Int(7));
    assert_eq!(
        first.global_object().unwrap(),
        second.global_object().unwrap()
    );
    // Separate runtimes are isolated.
    let other = Runtime::new().context();
    assert_eq!(
        other.eval("typeof shared").unwrap(),
        Value::String(JsString::from_static("undefined"))
    );
}

#[test]
fn calls_construct_and_properties() {
    let (runtime, context) = runtime();
    let Value::Object(add) = context
        .eval("(function (a, b) { return this.base + a + b; })")
        .unwrap()
    else {
        panic!("a function");
    };
    let add = runtime.as_callable(&add).unwrap().expect("callable");
    let receiver = context.new_object().unwrap();
    let base = runtime.intern_property_key("base").unwrap();
    assert!(
        context
            .set_property(&receiver, &base, Value::Int(10))
            .unwrap()
    );
    assert_eq!(
        context
            .call(
                &add,
                Value::Object(receiver.clone()),
                &[Value::Int(1), Value::Int(2)]
            )
            .unwrap(),
        Value::Int(13)
    );
    let Value::Object(point) = context
        .eval("(class Point { constructor(x) { this.x = x; } })")
        .unwrap()
    else {
        panic!("a class");
    };
    let point = runtime.as_callable(&point).unwrap().unwrap();
    assert!(runtime.is_constructor(&point).unwrap());
    let Value::Object(instance) = context.construct(&point, &[Value::Int(5)]).unwrap() else {
        panic!("an instance");
    };
    let x = runtime.intern_property_key("x").unwrap();
    assert_eq!(context.get_property(&instance, &x).unwrap(), Value::Int(5));
    assert_eq!(
        runtime.get_prototype_of(&instance).unwrap(),
        Some(
            match context
                .get_property(&point, runtime.intern_property_key("prototype").unwrap())
                .unwrap()
            {
                Value::Object(prototype) => prototype,
                _ => panic!("a prototype"),
            }
        )
    );
    // Not a constructor: a TypeError, as `new` throws.
    let Value::Object(arrow) = context.eval("() => 1").unwrap() else {
        panic!("an arrow function");
    };
    let arrow = runtime.as_callable(&arrow).unwrap().unwrap();
    assert!(!runtime.is_constructor(&arrow).unwrap());
    let result = context.construct(&arrow, &[]);
    assert!(thrown(&context, result).starts_with("TypeError"));
    // Descriptors.
    let object = context.new_object().unwrap();
    let key = runtime.intern_property_key("k").unwrap();
    assert!(
        context
            .define_own_property(
                &object,
                &key,
                &OrdinaryPropertyDescriptor::data(Value::Int(1), false, true, false)
            )
            .unwrap()
    );
    assert_eq!(
        context.get_own_property(&object, &key).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Data {
            value: Value::Int(1),
            writable: false,
            enumerable: true,
            configurable: false,
        })
    );
    assert!(!runtime.delete_property(&object, &key).unwrap());
    let getter = match context.eval("(function () { return 9; })").unwrap() {
        Value::Object(getter) => runtime.as_callable(&getter).unwrap().unwrap(),
        _ => panic!("a function"),
    };
    let accessor = runtime.intern_property_key("a").unwrap();
    assert!(
        context
            .define_own_property(
                &object,
                &accessor,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Callable(getter.clone())),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(
        context.get_property(&object, &accessor).unwrap(),
        Value::Int(9)
    );
    assert!(matches!(
        context.get_own_property(&object, &accessor).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Accessor {
            get: Some(_),
            set: None,
            ..
        })
    ));
    let keys = runtime.own_property_keys(&object).unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(
        runtime.property_key_to_js_string(&keys[0]).unwrap(),
        JsString::from_static("k")
    );
    assert!(runtime.has_own_property(&object, &accessor).unwrap());
    assert!(runtime.delete_property(&object, &accessor).unwrap());
    // Arrays and indices.
    let array = context
        .new_array_from_values(vec![Value::Int(1), Value::Int(2)])
        .unwrap();
    assert!(runtime.is_array_object(&array).unwrap());
    let length = runtime.intern_property_key("length").unwrap();
    assert_eq!(
        context.get_property(&array, &length).unwrap(),
        Value::Int(2)
    );
    let one = runtime.intern_property_key("1").unwrap();
    assert_eq!(context.get_property(&array, &one).unwrap(), Value::Int(2));
}

#[test]
fn symbols_and_conversions() {
    let (runtime, context) = runtime();
    let symbol = runtime
        .new_symbol(Some(JsString::from_static("tag")))
        .unwrap();
    assert_eq!(
        runtime.symbol_description(&symbol).unwrap(),
        Some(JsString::from_static("tag"))
    );
    let iterator = runtime
        .well_known_symbol(WellKnownSymbol::Iterator)
        .unwrap();
    assert_eq!(
        context.eval("Symbol.iterator").unwrap(),
        Value::Symbol(iterator.clone())
    );
    let array = context.new_array().unwrap();
    assert!(matches!(
        context.get_property(&array, &iterator).unwrap(),
        Value::Object(_)
    ));
    assert_eq!(
        context.to_js_string(&Value::Float(1.5)).unwrap(),
        JsString::from_static("1.5")
    );
    assert_eq!(
        context
            .to_number(&Value::String(JsString::from_static(" 12 ")))
            .unwrap(),
        12.0
    );
    assert_eq!(
        runtime
            .type_of(&context.eval("(function(){})").unwrap())
            .unwrap(),
        "function"
    );
    assert_eq!(
        runtime
            .print_value(
                &context
                    .eval("({a: [1, 'b'], m: new Map([[1, 2]])})")
                    .unwrap()
            )
            .unwrap(),
        "{ a: [ 1, \"b\" ], m: Map(1) { 1 => 2 } }"
    );
    assert!(Value::Float(f64::NAN).same_value(&Value::Float(f64::NAN)));
    assert!(!Value::Float(0.0).same_value(&Value::Float(-0.0)));
    assert!(Value::Int(1).strict_equal(&Value::Float(1.0)));
    let error = context
        .new_native_error(NativeErrorKind::Range, "bad")
        .unwrap();
    let Value::Object(error) = error else {
        panic!("an error")
    };
    assert!(runtime.is_error_object(&error).unwrap());
}

#[test]
fn jobs_promises_and_rejections() {
    let (runtime, context) = runtime();
    runtime.set_track_rejections(true).unwrap();
    let Value::Object(promise) = context.eval("var log = []; Promise.resolve(1).then(v => log.push(v)); Promise.reject(new Error('lost')); Promise.resolve(2)").unwrap() else {
        panic!("a promise");
    };
    assert!(runtime.is_job_pending().unwrap());
    let snapshot = runtime.promise_snapshot(&promise).unwrap().unwrap();
    assert_eq!(snapshot.state(), PromiseState::Fulfilled);
    assert_eq!(snapshot.result(), &Value::Int(2));
    assert_eq!(
        runtime.run_pending_job().unwrap(),
        PendingJobOutcome::Executed
    );
    runtime.run_jobs().unwrap();
    assert_eq!(runtime.run_pending_job().unwrap(), PendingJobOutcome::NoJob);
    assert_eq!(
        context.eval("log.join()").unwrap(),
        Value::String(JsString::from_static("1"))
    );
    let rejections = runtime.take_unhandled_rejections().unwrap();
    assert_eq!(rejections.len(), 1);
    assert!(
        runtime
            .print_value(&rejections[0].1)
            .unwrap()
            .starts_with("Error: lost")
    );
    // A handler attached later removes the rejection.
    context.eval("var p = Promise.reject(1)").unwrap();
    context.eval("p.catch(() => {})").unwrap();
    runtime.run_jobs().unwrap();
    assert!(runtime.take_unhandled_rejections().unwrap().is_empty());
    // A reaction that throws rejects its derived promise; the drain goes on.
    context
        .eval("Promise.resolve().then(() => { throw 0; })")
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(runtime.take_unhandled_rejections().unwrap().len(), 1);
}

#[derive(Default)]
struct Recorder {
    output: Rc<RefCell<String>>,
    events: Rc<RefCell<Vec<RejectionEvent>>>,
}

impl Host for Recorder {
    fn write(&mut self, _: Stream, text: &[u8]) {
        self.output
            .borrow_mut()
            .push_str(&String::from_utf8_lossy(text));
    }

    fn now_ms(&mut self) -> f64 {
        86_400_000.0
    }

    fn random_seed(&mut self) -> u64 {
        1
    }

    fn promise_rejection(&mut self, event: RejectionEvent, _: CoreValue) {
        self.events.borrow_mut().push(event);
    }
}

#[test]
fn the_host_receives_output_time_and_rejections() {
    let host = Recorder::default();
    let output = Rc::clone(&host.output);
    let events = Rc::clone(&host.events);
    let runtime = Runtime::with_host(host, RuntimeOptions::default());
    let context = runtime.context();
    context.install_qjs_helpers(&QjsHelpers::default()).unwrap();
    context
        .eval("print('hi', {a: 1}); console.log(Date.now())")
        .unwrap();
    assert_eq!(*output.borrow(), "hi { a: 1 }\n86400000\n");
    context
        .eval("var q = Promise.reject(0); q.then(undefined, () => {})")
        .unwrap();
    assert_eq!(
        *events.borrow(),
        [RejectionEvent::Rejected, RejectionEvent::Handled]
    );
    // The seed comes from the host: the same sequence twice.
    let first = Runtime::with_host(Recorder::default(), RuntimeOptions::default())
        .context()
        .eval("Math.random()")
        .unwrap();
    let second = Runtime::with_host(Recorder::default(), RuntimeOptions::default())
        .context()
        .eval("Math.random()")
        .unwrap();
    assert_eq!(first, second);
}

#[test]
fn partial_hosts_keep_the_process_file_service() {
    let path = std::env::temp_dir().join(format!(
        "oxide-host-default-file-{}.txt",
        std::process::id()
    ));
    std::fs::write(&path, "process file contents\n").unwrap();
    let runtime = Runtime::with_host(Recorder::default(), RuntimeOptions::default());
    let context = runtime.context();
    context
        .install_qjs_helpers(&QjsHelpers {
            std: true,
            ..QjsHelpers::default()
        })
        .unwrap();
    let result = context.eval(&format!("read({:?})", path.to_string_lossy()));
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        result.unwrap(),
        Value::String(JsString::from_static("process file contents\n"))
    );
}

#[test]
fn collection_and_performance_use_their_own_host_clocks() {
    use quickjs_oxide::engine::api::core::Monotonic;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static TICKS: AtomicU64 = AtomicU64::new(0);
    fn now_ns() -> u64 {
        TICKS.fetch_add(100, Ordering::Relaxed)
    }
    struct Clocks;
    impl Host for Clocks {
        fn monotonic(&mut self) -> Monotonic {
            Monotonic::new(now_ns)
        }

        fn performance_now_ms(&mut self) -> f64 {
            123.75
        }
    }

    let runtime = Runtime::with_host(
        Clocks,
        RuntimeOptions {
            min_heap: 0,
            ..RuntimeOptions::default()
        },
    );
    let context = runtime.context();
    context.install_qjs_helpers(&QjsHelpers::default()).unwrap();
    assert_eq!(
        context.eval("performance.now()").unwrap(),
        Value::Float(123.75)
    );
    let before = runtime.gc_stats().unwrap();
    assert!(before.collections > 0);
    assert_eq!(
        before.total_pause,
        Duration::from_nanos(before.collections * 100)
    );
    runtime.run_gc().unwrap();
    let after = runtime.gc_stats().unwrap();
    assert_eq!(after.collections - before.collections, 1);
    assert_eq!(
        after.total_pause - before.total_pause,
        Duration::from_nanos(100)
    );
}

#[cfg(feature = "test262-host")]
#[test]
fn spawned_agents_keep_blocking_wait_support() {
    use quickjs_oxide::engine::api::core::{SystemHost, test262::Worker};

    let mut worker = Worker::new(true, Box::new(SystemHost.into_core())).unwrap();
    let script = worker
        .compile_script(
            r#"$262.agent.start(`
                const values = new Int32Array(new SharedArrayBuffer(4));
                $262.agent.report(Atomics.wait(values, 0, 0, 0));
            `);"#,
            "agent-wait.js",
        )
        .unwrap();
    worker.run_script(script).unwrap();
    worker.join_agents();
    let report = worker
        .compile_script("print($262.agent.getReport())", "agent-report.js")
        .unwrap();
    worker.run_script(report).unwrap();
    assert_eq!(worker.take_print_log(), ["timed-out"]);
}

struct Files;

impl ModuleLoader for Files {
    fn load(
        &mut self,
        scope: &mut ModuleScope<'_>,
        name: &str,
        attributes: &ModuleImportAttributes,
    ) -> Result<ModuleSource, Value> {
        let json = attributes.effective().is_some();
        match name {
            "dep.js" => Ok(ModuleSource::source("export const answer = 42;")),
            "meta.js" => Ok(ModuleSource::Source {
                text: b"export const url = import.meta.url;".to_vec(),
                import_meta: vec![(
                    "url".into(),
                    Value::String(JsString::from_static("file:///meta.js")),
                )],
            }),
            "data.json" if json => Ok(ModuleSource::Json(b"{\"n\": 1}".to_vec())),
            "data.json5" => Ok(ModuleSource::Json5(
                b"{n: +2, /* c */ 'm': [0x10,],}".to_vec(),
            )),
            "compiled.js" => scope
                .compile_module("compiled.js", b"export default 'via scope';", Vec::new())
                .map(ModuleSource::Compiled),
            "broken.js" => scope
                .compile_module("broken.js", b"export let = ;", Vec::new())
                .map(ModuleSource::Compiled),
            _ => Err(scope
                .new_native_error(
                    NativeErrorKind::Reference,
                    &format!("could not load module filename '{name}'"),
                )
                .unwrap()),
        }
    }
}

fn run_module(context: &mut Context, source: &str) -> Result<Value, String> {
    let runtime = context.runtime().clone();
    let module = context
        .compile_module_bytes_with_filename(source.as_bytes(), "main.js")
        .map_err(|error| thrown::<()>(context, Err(error)))?;
    let promise = match context.execute_module(&module) {
        Ok(Value::Object(promise)) => promise,
        Ok(other) => panic!("not a promise: {other:?}"),
        Err(error) => return Err(thrown::<()>(context, Err(error))),
    };
    runtime.run_jobs().unwrap();
    let snapshot = runtime.promise_snapshot(&promise).unwrap().unwrap();
    match snapshot.state() {
        PromiseState::Fulfilled => Ok(snapshot.result().clone()),
        PromiseState::Rejected => Err(runtime.print_value(snapshot.result()).unwrap()),
        PromiseState::Pending => Err("pending".into()),
    }
}

#[test]
fn modules_load_through_the_loader_and_its_scope() {
    let (runtime, mut context) = runtime();
    runtime.set_module_loader(Files).unwrap();
    run_module(
        &mut context,
        "import { answer } from './dep.js'; import { url } from 'meta.js'; \
         import data from 'data.json' with { type: 'json' }; import five from 'data.json5'; \
         import compiled from 'compiled.js'; \
         globalThis.result = [answer, url, data.n, five.n, five.m[0], compiled].join();",
    )
    .unwrap();
    assert_eq!(
        context.eval("result").unwrap(),
        Value::String(JsString::from_static("42,file:///meta.js,1,2,16,via scope"))
    );
    // The loader's error is thrown as it made it.
    let error = run_module(&mut context, "import 'missing.js';").unwrap_err();
    assert!(
        error.starts_with("ReferenceError: could not load module filename 'missing.js'"),
        "{error}"
    );
    let error = run_module(&mut context, "import 'broken.js';").unwrap_err();
    assert!(error.starts_with("SyntaxError"), "{error}");
    // `import()` goes through the same loader.
    context
        .eval("import('./dep.js').then(m => globalThis.dynamic = m.answer)")
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("dynamic").unwrap(), Value::Int(42));
}

#[test]
fn failed_module_loads_do_not_leave_half_built_records_reachable() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let source = match name {
                "star.mjs" => "export * from 'missing:mod';",
                "indirect.mjs" => "export { x } from 'missing:mod';",
                "reexport.mjs" => "import { x } from 'missing:mod'; export { x };",
                "namespace.mjs" => "export * as ns from 'missing:mod';",
                "import_binding.mjs" => "import { x } from 'missing:mod'; export const y = x;",
                "side_effect.mjs" => "import 'missing:mod';",
                "cycle_a.mjs" => "import './cycle_c.mjs'; export * from 'missing:mod';",
                "cycle_c.mjs" => "export * from './cycle_a.mjs';",
                "with_good_sibling.mjs" => "import './good.mjs'; export * from 'missing:mod';",
                "retry.mjs" => "export * from 'late.mjs';",
                _ => {
                    return Err(scope
                        .new_native_error(
                            NativeErrorKind::Reference,
                            &format!("could not load '{name}'"),
                        )
                        .unwrap());
                }
            };
            Ok(ModuleSource::source(source))
        }
    }

    let (runtime, mut context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    context
        .define_module("good.mjs", vec![("answer".into(), Value::Int(42))])
        .unwrap();

    // Every failing import form must reject on both the first and second attempt
    // instead of panicking or silently resolving an empty namespace.
    for specifier in [
        "./star.mjs",
        "./indirect.mjs",
        "./reexport.mjs",
        "./namespace.mjs",
        "./import_binding.mjs",
        "./side_effect.mjs",
    ] {
        let script = format!(
            "globalThis.log = [];\n\
             try {{ await import('{specifier}'); log.push('ok1'); }} catch (e) {{ log.push('err1:' + e.message); }}\n\
             try {{ await import('{specifier}'); log.push('ok2'); }} catch (e) {{ log.push('err2:' + e.message); }}"
        );
        run_module(&mut context, &script).unwrap();
        assert_eq!(
            context.eval("log.join('|')").unwrap(),
            string("err1:could not load 'missing:mod'|err2:could not load 'missing:mod'"),
            "specifier {specifier}"
        );
    }

    // A cyclic sibling that referenced the failing module must also be evicted
    // so importing it later does not traverse a half-built record.
    run_module(
        &mut context,
        "globalThis.cycleLog = [];\n\
         try { await import('./cycle_a.mjs'); cycleLog.push('ok-a'); } catch (e) { cycleLog.push('a:' + e.message); }\n\
         try { await import('./cycle_c.mjs'); cycleLog.push('ok-c'); } catch (e) { cycleLog.push('c:' + e.message); }",
    )
    .unwrap();
    assert_eq!(
        context.eval("cycleLog.join('|')").unwrap(),
        string("a:could not load 'missing:mod'|c:could not load 'missing:mod'")
    );

    // An independent valid sibling loaded before the failure remains intact.
    run_module(
        &mut context,
        "globalThis.siblingLog = [];\n\
         try { await import('./with_good_sibling.mjs'); } catch (e) { siblingLog.push(e.message); }\n\
         const good = await import('./good.mjs');\n\
         siblingLog.push(String(good.answer));",
    )
    .unwrap();
    assert_eq!(
        context.eval("siblingLog.join('|')").unwrap(),
        string("could not load 'missing:mod'|42")
    );

    // A previously failed module succeeds once its missing dependency becomes available.
    run_module(
        &mut context,
        "globalThis.retryFirst = '';\n\
         try { await import('./retry.mjs'); } catch (e) { retryFirst = e.message; }",
    )
    .unwrap();
    assert_eq!(
        context.eval("retryFirst").unwrap(),
        string("could not load 'late.mjs'")
    );
    context
        .define_module("late.mjs", vec![("value".into(), Value::Int(7))])
        .unwrap();
    run_module(
        &mut context,
        "const mod = await import('./retry.mjs'); globalThis.retrySecond = mod.value;",
    )
    .unwrap();
    assert_eq!(context.eval("retrySecond").unwrap(), Value::Int(7));

    // Retrying a precompiled entry with the same ModuleBytecodeRef preserves
    // the entry after a dependency load failure.
    let entry = context
        .compile_module_with_filename(
            "import { answer } from 'late_entry.mjs'; globalThis.precompiledRetry = answer;",
            "precompiled_entry.mjs",
        )
        .unwrap();
    let first_attempt = context.execute_module(&entry).map(|_| ());
    let first_error = thrown::<()>(&context, first_attempt);
    assert!(
        first_error.contains("could not load 'late_entry.mjs'"),
        "{first_error}"
    );
    context
        .define_module("late_entry.mjs", vec![("answer".into(), Value::Int(99))])
        .unwrap();
    let Value::Object(promise) = context.execute_module(&entry).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    runtime.run_jobs().unwrap();
    assert_eq!(
        runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
        PromiseState::Fulfilled
    );
    assert_eq!(context.eval("precompiledRetry").unwrap(), Value::Int(99));
}

#[test]
fn evicted_failed_module_records_are_collected_by_gc() {
    use std::cell::Cell;

    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    struct SentinelLoader {
        root_dropped: Rc<Cell<bool>>,
        cycle_dropped: Rc<Cell<bool>>,
        sibling_dropped: Rc<Cell<bool>>,
    }

    impl ModuleLoader for SentinelLoader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let (text, flag) = match name {
                "gc_root.mjs" => (
                    "void import.meta; import './gc_sibling.mjs'; import './gc_cycle.mjs'; export * from 'missing:gc';",
                    &self.root_dropped,
                ),
                "gc_cycle.mjs" => (
                    "void import.meta; export * from './gc_root.mjs';",
                    &self.cycle_dropped,
                ),
                "gc_sibling.mjs" => (
                    "void import.meta; export const kept = 1;",
                    &self.sibling_dropped,
                ),
                _ => {
                    return Err(scope
                        .new_native_error(
                            NativeErrorKind::Reference,
                            &format!("could not load '{name}'"),
                        )
                        .unwrap());
                }
            };
            let sentinel = scope
                .new_host_object(DropFlag(Rc::clone(flag)), None)
                .map_err(|_| Value::Undefined)?;
            Ok(ModuleSource::Source {
                text: text.as_bytes().to_vec(),
                import_meta: vec![("sentinel".into(), Value::Object(sentinel))],
            })
        }
    }

    let root_dropped = Rc::new(Cell::new(false));
    let cycle_dropped = Rc::new(Cell::new(false));
    let sibling_dropped = Rc::new(Cell::new(false));

    let (runtime, mut context) = runtime();
    runtime
        .set_module_loader(SentinelLoader {
            root_dropped: Rc::clone(&root_dropped),
            cycle_dropped: Rc::clone(&cycle_dropped),
            sibling_dropped: Rc::clone(&sibling_dropped),
        })
        .unwrap();

    run_module(
        &mut context,
        "globalThis.gcLoadErr = '';\n\
         try { await import('./gc_root.mjs'); } catch (e) { gcLoadErr = e.message; }",
    )
    .unwrap();
    assert_eq!(
        context.eval("gcLoadErr").unwrap(),
        string("could not load 'missing:gc'")
    );

    runtime.run_gc().unwrap();
    assert!(
        root_dropped.get(),
        "failed root module record stayed rooted after eviction"
    );
    assert!(
        cycle_dropped.get(),
        "evicted cyclic sibling module record stayed rooted after eviction"
    );
    assert!(
        !sibling_dropped.get(),
        "independent valid sibling module record should remain rooted"
    );
}

#[test]
fn preloaded_import_meta_values_are_released_once_module_loads() {
    use std::cell::Cell;

    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let (runtime, context) = runtime();

    // Direct load: deleting `import.meta.hold` allows GC to collect the host
    // object once the module is cached in the core and the handle is dropped.
    let direct_dropped = Rc::new(Cell::new(false));
    let direct_hold = context
        .new_host_object(DropFlag(Rc::clone(&direct_dropped)), None)
        .unwrap();
    let direct = context
        .compile_module_bytes_with_import_meta(
            b"delete import.meta.hold;",
            "direct_release_meta.mjs",
            vec![("hold".into(), Value::Object(direct_hold))],
        )
        .unwrap();
    let Value::Object(promise) = context.execute_module(&direct).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    runtime.run_jobs().unwrap();
    assert_eq!(
        runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
        PromiseState::Fulfilled
    );
    drop(promise);
    drop(direct);
    runtime.run_gc().unwrap();
    assert!(
        direct_dropped.get(),
        "preloaded import.meta value stayed rooted after the module loaded"
    );

    // Failed load followed by retry: the preloaded entry stays alive across the
    // failed attempt, then releases its `import.meta` values once retry succeeds.
    let retry_dropped = Rc::new(Cell::new(false));
    let retry_hold = context
        .new_host_object(DropFlag(Rc::clone(&retry_dropped)), None)
        .unwrap();
    let retry = context
        .compile_module_bytes_with_import_meta(
            b"import { ok } from 'late_release.mjs'; delete import.meta.hold; globalThis.releaseRetry = ok;",
            "retry_release_meta.mjs",
            vec![("hold".into(), Value::Object(retry_hold))],
        )
        .unwrap();
    let first_attempt = context.execute_module(&retry).map(|_| ());
    let first_error = thrown::<()>(&context, first_attempt);
    assert!(
        first_error.contains("could not load module filename 'late_release.mjs'"),
        "{first_error}"
    );
    runtime.run_gc().unwrap();
    assert!(
        !retry_dropped.get(),
        "preloaded entry should stay alive until retry succeeds"
    );

    context
        .define_module("late_release.mjs", vec![("ok".into(), Value::Int(123))])
        .unwrap();
    let Value::Object(promise) = context.execute_module(&retry).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    runtime.run_jobs().unwrap();
    assert_eq!(
        runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
        PromiseState::Fulfilled
    );
    assert_eq!(context.eval("releaseRetry").unwrap(), Value::Int(123));
    drop(promise);
    drop(retry);
    runtime.run_gc().unwrap();
    assert!(
        retry_dropped.get(),
        "preloaded import.meta value stayed rooted after retry succeeded"
    );
}

#[test]
fn async_module_order_is_shared_across_interleaved_graphs() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let source = match name {
                "shared.js" => {
                    "await new Promise(resolve => { globalThis.release = resolve; }); \
                     order.push('shared');"
                }
                "left.js" => {
                    "import 'shared.js'; order.push('left-start'); \
                     await 0; order.push('left-end');"
                }
                "right.js" => "import 'shared.js'; order.push('right');",
                _ => {
                    return Err(scope
                        .new_native_error(NativeErrorKind::Reference, name)
                        .unwrap());
                }
            };
            Ok(ModuleSource::source(source))
        }
    }
    let (runtime, context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    context.eval("globalThis.order = []").unwrap();
    let left = context
        .compile_module_with_filename("import 'left.js'; order.push('root-a');", "root-a.js")
        .unwrap();
    let right = context
        .compile_module_with_filename("import 'right.js'; order.push('root-b');", "root-b.js")
        .unwrap();
    let Value::Object(left) = context.execute_module(&left).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    let Value::Object(right) = context.execute_module(&right).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    // Another runtime can evaluate and drain its graph while both remain pending.
    let other = Runtime::new();
    let mut other_context = other.new_context().unwrap();
    run_module(&mut other_context, "await 0; globalThis.done = 42;").unwrap();
    assert_eq!(other_context.eval("done").unwrap(), Value::Int(42));
    assert_eq!(context.eval("order.join()").unwrap(), string(""));
    context.eval("release()").unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(
        context.eval("order.join()").unwrap(),
        string("shared,left-start,right,root-b,left-end,root-a")
    );
    for promise in [left, right] {
        assert_eq!(
            runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
            PromiseState::Fulfilled
        );
    }
}

struct Reentrant(Runtime);

impl ModuleLoader for Reentrant {
    fn load(
        &mut self,
        scope: &mut ModuleScope<'_>,
        _: &str,
        _: &ModuleImportAttributes,
    ) -> Result<ModuleSource, Value> {
        // Re-entering the API without the scope is an error, not a panic.
        assert_eq!(self.0.context().eval("1"), Err(RuntimeError::Reentered));
        // A value cloned and dropped inside the callback.
        let object = Value::Object(scope.new_object().unwrap());
        let copy = object.clone();
        drop(object);
        drop(copy);
        Ok(ModuleSource::source("export default 1;"))
    }
}

#[test]
fn reentry_from_a_callback_is_an_error_and_values_drop_later() {
    let (runtime, mut context) = runtime();
    runtime
        .set_module_loader(Reentrant(runtime.clone()))
        .unwrap();
    assert_eq!(
        run_module(&mut context, "import x from 'x.js'; globalThis.x = x;").unwrap(),
        Value::Undefined
    );
    assert_eq!(context.eval("x").unwrap(), Value::Int(1));
}

#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "a collection at every allocation makes filling 8 MiB take minutes"
)]
fn a_heap_cap_surfaces_as_out_of_memory() {
    let runtime = Runtime::with_options(RuntimeOptions {
        heap: HeapLimits { max_bytes: 8 << 20 },
        ..RuntimeOptions::default()
    });
    let context = runtime.context();
    assert_eq!(
        context.eval("var keep = []; for (;;) keep.push({ a: keep.length });"),
        Err(RuntimeError::OutOfMemory)
    );
}

#[test]
fn memory_report_counts_a_known_graph() {
    let (runtime, context) = runtime();
    runtime.run_gc().unwrap();
    let before = runtime.memory_report().unwrap();
    context
        .eval("var graph = []; for (var i = 0; i < 1000; i++) graph.push({});")
        .unwrap();
    runtime.run_gc().unwrap();
    let after = runtime.memory_report().unwrap();
    assert_eq!(after.objects.live - before.objects.live, 1001);
    context.eval("graph = null").unwrap();
    runtime.run_gc().unwrap();
    let freed = runtime.memory_report().unwrap();
    assert_eq!(freed.objects.live, before.objects.live);
    assert!(freed.reserved_bytes() > 0);
    assert_eq!(freed.cap, usize::MAX);
    assert!(freed.code.units > 0);
    let text = freed.to_string();
    assert!(text.contains("objects"), "{text}");
}

#[test]
fn symbol_rope_description_survives_collection_without_other_string_roots() {
    let (runtime, context) = runtime();
    context.eval("var retainedSymbol = (() => { let a = 'a'.repeat(256); let b = 'b'.repeat(256); return Symbol(a + b); })();").unwrap();
    runtime.run_gc().unwrap();
    // Read before allocating replacement strings in JS: reusing the freed slots
    // for identical contents could hide premature collection of the rope halves.
    let result = context.eval("retainedSymbol.description").unwrap();
    assert_eq!(
        text(&result),
        format!("{}{}", "a".repeat(256), "b".repeat(256))
    );
}

#[test]
fn execution_turns_and_the_stats_entries() {
    let (runtime, context) = runtime();
    context.eval("Promise.resolve().then(() => {})").unwrap();
    let inside = runtime.with_execution_turn(|| runtime.run_pending_job());
    assert!(matches!(inside, Err(RuntimeError::Invariant(_))));
    assert_eq!(
        runtime.run_pending_job().unwrap(),
        PendingJobOutcome::Executed
    );
    assert!(runtime.gc_report().unwrap().starts_with("gc: "));
    let disassembly = runtime
        .disassemble(b"function f(a) { return a + 1; }", "d.js")
        .unwrap();
    assert!(disassembly.contains("AddI"), "{disassembly}");
    assert_eq!(
        runtime.run_gc().unwrap().collections,
        runtime.gc_stats().unwrap().collections
    );
}

#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "gc-stress collects at every allocation"
)]
fn a_manual_gc_policy_collects_only_when_asked() {
    let (runtime, context) = runtime();
    runtime.set_gc_policy(GcPolicy::Manual).unwrap();
    assert_eq!(runtime.gc_policy().unwrap(), GcPolicy::Manual);
    let before = runtime.gc_stats().unwrap().collections;
    context
        .eval("for (var i = 0; i < 200000; i++) ({ i });")
        .unwrap();
    assert_eq!(runtime.gc_stats().unwrap().collections, before);
    runtime.set_gc_policy(GcPolicy::Automatic).unwrap();
    context
        .eval("for (var i = 0; i < 200000; i++) ({ i });")
        .unwrap();
    assert!(runtime.gc_stats().unwrap().collections > before);
}

// ---- host functions ----

use quickjs_oxide::engine::api::core::{FunctionOptions, Js, JsResult, Scope};

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.to_utf8_lossy(),
        other => panic!("not a string: {other:?}"),
    }
}

fn string(text: &str) -> Value {
    Value::String(JsString::try_from_utf8(text).unwrap())
}

#[test]
fn a_host_function_on_the_global_object_reads_its_call() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "describe", 2, |scope: &mut Scope<'_>| {
            let mut parts = vec![scope.argc().to_string()];
            for value in scope.args() {
                parts.push(scope.type_of(&value)?);
            }
            Ok(string(&parts.join(",")))
        })
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("describe(undefined, null, true, 1, 1.5, 2n, 's', Symbol(), {}, () => 0)")
                .unwrap()
        ),
        "10,undefined,object,boolean,number,number,bigint,string,symbol,object,function"
    );
    // Fewer arguments than `length`, and the property's attributes.
    assert_eq!(text(&context.eval("describe()").unwrap()), "0");
    assert_eq!(
        text(
            &context
                .eval(
                    "var d = Object.getOwnPropertyDescriptor(globalThis, 'describe'); \
                     [d.writable, d.enumerable, d.configurable, describe.name, describe.length].join()"
                )
                .unwrap()
        ),
        "true,false,true,describe,2"
    );
    let _ = runtime;
}

#[test]
fn a_method_reads_its_receiver_and_captured_values() {
    let (_, context) = runtime();
    let counter = context
        .new_function(
            FunctionOptions::new("next").data(vec![Value::Int(0)]),
            |scope: &mut Scope<'_>| {
                let Value::Int(n) = scope.data(0) else {
                    panic!("the captured count");
                };
                scope.set_data(0, Value::Int(n + 1))?;
                let this = scope.this();
                let key = PropertyKeyText::key(scope, "base")?;
                let base = match this {
                    Value::Object(object) => scope.get_property(&object, &key)?,
                    _ => Value::Undefined,
                };
                let base = scope.to_number(&base)?;
                Ok(Value::number(base + f64::from(n + 1)))
            },
        )
        .unwrap();
    let object = context.new_object().unwrap();
    let key = context.runtime().intern_property_key("next").unwrap();
    context
        .set_property(&object, &key, Value::from(counter))
        .unwrap();
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("o").unwrap();
    context
        .set_property(&global, &key, Value::Object(object))
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("o.base = 10; [o.next(), o.next(), o.next()].join()")
                .unwrap()
        ),
        "11,12,13"
    );
}

/// A helper that reads a key through either handle.
struct PropertyKeyText;

impl PropertyKeyText {
    fn key(
        js: &mut impl Js,
        name: &str,
    ) -> JsResult<quickjs_oxide::engine::api::core::PropertyKey> {
        let _ = js.global_object()?;
        Ok(
            quickjs_oxide::engine::api::core::PropertyKey::from_js_string(JsString::try_from_utf8(
                name,
            )?),
        )
    }
}

/// Code generic over where it runs: a `Context` or a host function's
/// `Scope`.
fn make_point(js: &mut impl Js, x: f64) -> JsResult<quickjs_oxide::engine::api::core::ObjectRef> {
    let point = js.new_object()?;
    let key = PropertyKeyText::key(js, "x")?;
    js.set_property(&point, &key, Value::number(x))?;
    Ok(point)
}

#[test]
fn code_generic_over_js_runs_on_both_handles() {
    let (_, mut context) = runtime();
    let point = make_point(&mut context, 1.0).unwrap();
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("p").unwrap();
    context
        .set_property(&global, &key, Value::Object(point))
        .unwrap();
    context
        .define_function(&global, "point", 1, |scope: &mut Scope<'_>| {
            let x = scope.arg(0);
            let x = scope.to_number(&x)?;
            Ok(Value::Object(make_point(scope, x)?))
        })
        .unwrap();
    assert_eq!(context.eval("p.x + point(2).x").unwrap(), Value::Int(3));
}

#[test]
fn errors_cross_the_boundary_with_their_values() {
    let (_, context) = runtime();
    let global = context.global_object().unwrap();
    // A script closure's throw propagates through `?` to the script's catch.
    context
        .define_function(&global, "invoke", 1, |scope: &mut Scope<'_>| {
            let Value::Object(function) = scope.arg(0) else {
                return Err(scope.throw_error(NativeErrorKind::Type, "not a function"));
            };
            let function = scope.as_callable(&function)?.expect("callable");
            scope.call(&function, Value::Undefined, &[])
        })
        .unwrap();
    assert_eq!(
        context
            .eval(
                "var thrown = {}; \
                 try { invoke(function () { throw thrown; }); } catch (e) { e === thrown }"
            )
            .unwrap(),
        Value::Bool(true)
    );
    // An error thrown from Rust, with a stack naming the calling line.
    context
        .define_function(&global, "require_x", 1, |scope: &mut Scope<'_>| {
            Err(scope.throw_error(NativeErrorKind::Type, "x is required"))
        })
        .unwrap();
    let result = context
        .eval_with_filename(
            "\n\ntry { require_x(); } catch (e) { [e instanceof TypeError, e.message, e.stack].join('|') }",
            "caller.js",
        )
        .unwrap();
    let result = text(&result);
    assert!(
        result.starts_with(
            "true|x is required|    at require_x (native)\n    at <eval> (caller.js:3"
        ),
        "{result}"
    );
    // Engine errors become InternalErrors the script can catch.
    context
        .define_function(&global, "broken", 0, |_: &mut Scope<'_>| {
            Err(RuntimeError::Invariant("a broken host"))
        })
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("try { broken() } catch (e) { e.name + ': ' + e.message }")
                .unwrap()
        ),
        "InternalError: invariant violated: a broken host"
    );
}

/// Each level is a host call and a script call nested on the native stack,
/// as deep as a builtin's re-entry: the test declares a stack that holds a
/// thousand of them in a debug build.
#[test]
fn rust_and_javascript_recurse_through_each_other() {
    const STACK: usize = 256 << 20;
    let depth = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            quickjs_oxide::engine::api::declare_thread_stack(STACK);
            let (_, context) = runtime();
            let global = context.global_object().unwrap();
            context
                .define_function(&global, "down", 1, |scope: &mut Scope<'_>| {
                    let n = scope.arg(0);
                    let n = scope.to_number(&n)?;
                    if n == 0.0 {
                        return Ok(Value::Int(0));
                    }
                    let global = scope.global_object()?;
                    let key = PropertyKeyText::key(scope, "viaScript")?;
                    let Value::Object(next) = scope.get_property(&global, &key)? else {
                        panic!("viaScript");
                    };
                    let next = scope.as_callable(&next)?.expect("callable");
                    let depth = scope.call(&next, Value::Undefined, &[Value::number(n - 1.0)])?;
                    let depth = scope.to_number(&depth)?;
                    Ok(Value::number(depth + 1.0))
                })
                .unwrap();
            context
                .eval("function viaScript(n) { return down(n); } down(1000)")
                .unwrap()
                .as_number()
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(depth, Some(1000.0));
}

#[test]
fn values_a_host_function_keeps_outlive_its_call() {
    let (_, context) = runtime();
    let kept: Rc<RefCell<Vec<Value>>> = Rc::default();
    let store = Rc::clone(&kept);
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "keep", 1, move |scope: &mut Scope<'_>| {
            store.borrow_mut().push(scope.arg(0));
            Ok(Value::Undefined)
        })
        .unwrap();
    context
        .eval("keep({ tag: 'a' }); keep('text'); keep([1, 2])")
        .unwrap();
    context.runtime().run_gc().unwrap();
    let kept = kept.borrow();
    let Value::Object(first) = &kept[0] else {
        panic!("an object");
    };
    let key = context.runtime().intern_property_key("tag").unwrap();
    assert_eq!(text(&context.get_property(first, &key).unwrap()), "a");
    assert_eq!(text(&kept[1]), "text");
    assert_eq!(context.runtime().print_value(&kept[2]).unwrap(), "[ 1, 2 ]");
}

#[test]
fn a_runtime_whose_function_captured_a_handle_drops() {
    let watch = Rc::new(());
    {
        let (_, context) = runtime();
        let object = context.new_object().unwrap();
        let watched = Rc::clone(&watch);
        let global = context.global_object().unwrap();
        context
            .define_function(&global, "f", 0, move |_: &mut Scope<'_>| {
                let _ = (&object, &watched);
                Ok(Value::Undefined)
            })
            .unwrap();
        assert_eq!(Rc::strong_count(&watch), 2);
    }
    assert_eq!(Rc::strong_count(&watch), 1, "the runtime leaked");
}

#[test]
fn a_handle_used_after_its_runtime_dropped_is_an_error() {
    let (_, context) = runtime();
    let object = context.new_object().unwrap();
    drop(context);
    let (_, other) = runtime();
    assert_eq!(
        other.get_prototype_of(&object),
        Err(RuntimeError::Invariant("a value of a dropped runtime"))
    );
}

#[test]
fn a_panic_in_a_host_function_poisons_the_runtime() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "boom", 0, |_: &mut Scope<'_>| -> JsResult<Value> {
            panic!("host bug")
        })
        .unwrap();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| context.eval("boom()")));
    assert!(outcome.is_err());
    assert_eq!(context.eval("1"), Err(RuntimeError::Poisoned));
    assert_eq!(runtime.run_gc().map(drop), Err(RuntimeError::Poisoned));
    assert_eq!(
        RuntimeError::Poisoned.to_string(),
        "the runtime is poisoned: a host function panicked"
    );
}

#[test]
fn a_host_function_uses_its_scope_not_the_context() {
    let (_, context) = runtime();
    let outer = context.clone();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "nested", 0, move |scope: &mut Scope<'_>| {
            assert_eq!(outer.eval("1"), Err(RuntimeError::Reentered));
            assert_eq!(
                scope.compile_module("export default 1").map(drop),
                Err(RuntimeError::Unsupported("modules inside a host function"))
            );
            scope.eval("6 * 7")
        })
        .unwrap();
    assert_eq!(context.eval("nested()").unwrap(), Value::Int(42));
}

#[test]
fn a_constructor_sees_new_and_new_target() {
    let (_, context) = runtime();
    let point = context
        .new_function(
            FunctionOptions::new("Point").length(1).constructor(),
            |scope: &mut Scope<'_>| {
                if !scope.is_construct() {
                    return Err(scope.throw_error(NativeErrorKind::Type, "use new"));
                }
                let target = scope.new_target();
                let callee = scope.callee();
                assert_eq!(target, Value::from(callee));
                let x = scope.arg(0);
                Ok(Value::Object(make_point(scope, scope_number(x))?))
            },
        )
        .unwrap();
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("Point").unwrap();
    context
        .set_property(&global, &key, Value::from(point))
        .unwrap();
    assert_eq!(context.eval("new Point(5).x").unwrap(), Value::Int(5));
    assert_eq!(
        text(
            &context
                .eval("try { Point(1) } catch (e) { e.message }")
                .unwrap()
        ),
        "use new"
    );
    let plain = context
        .new_function(FunctionOptions::new("plain"), |_: &mut Scope<'_>| {
            Ok(Value::Undefined)
        })
        .unwrap();
    assert!(matches!(
        context.construct(&plain, &[]),
        Err(RuntimeError::Exception(_))
    ));
}

fn scope_number(value: Value) -> f64 {
    value.as_number().unwrap_or(f64::NAN)
}

#[derive(Debug)]
struct Counter(std::cell::Cell<i32>);

#[test]
fn host_objects_carry_the_embedders_value() {
    let (_, context) = runtime();
    let prototype = context.new_object().unwrap();
    context
        .define_function(&prototype, "bump", 0, |scope: &mut Scope<'_>| {
            let Some(counter) = scope.this_host_data::<Counter>()? else {
                return Err(scope.throw_error(NativeErrorKind::Type, "not a Counter"));
            };
            counter.0.set(counter.0.get() + 1);
            Ok(Value::Int(counter.0.get()))
        })
        .unwrap();
    let counter = context
        .new_host_object(Counter(std::cell::Cell::new(40)), Some(&prototype))
        .unwrap();
    assert!(context.host_data::<String>(&counter).unwrap().is_none());
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("counter").unwrap();
    context
        .set_property(&global, &key, Value::Object(counter.clone()))
        .unwrap();
    assert_eq!(
        context.eval("counter.bump(); counter.bump()").unwrap(),
        Value::Int(42)
    );
    assert_eq!(
        text(
            &context
                .eval("try { counter.bump.call({}) } catch (e) { e.message }")
                .unwrap()
        ),
        "not a Counter"
    );
    let datum = context.host_data::<Counter>(&counter).unwrap().unwrap();
    assert_eq!(datum.0.get(), 42);
    assert!(context.host_data::<Counter>(&prototype).unwrap().is_none());
}

#[test]
fn a_host_object_reads_as_an_ordinary_object() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    let plain = context
        .new_host_object(Counter(std::cell::Cell::new(0)), None)
        .unwrap();
    let key = runtime.intern_property_key("plain").unwrap();
    context
        .set_property(&global, &key, Value::Object(plain.clone()))
        .unwrap();
    context.eval("plain.x = 1").unwrap();
    assert_eq!(
        runtime.print_value(&Value::Object(plain)).unwrap(),
        "Object { x: 1 }"
    );
    assert_eq!(
        text(
            &context
                .eval("typeof plain + ' ' + Object.prototype.toString.call(plain)")
                .unwrap()
        ),
        "object [object Object]"
    );
    let Value::Object(prototype) = context
        .eval("({ [Symbol.toStringTag]: 'Counter' })")
        .unwrap()
    else {
        panic!("an object");
    };
    let tagged = context
        .new_host_object(Counter(std::cell::Cell::new(0)), Some(&prototype))
        .unwrap();
    let key = runtime.intern_property_key("tagged").unwrap();
    context
        .set_property(&global, &key, Value::Object(tagged))
        .unwrap();
    assert_eq!(
        text(&context.eval("String(tagged)").unwrap()),
        "[object Counter]"
    );
}

#[test]
fn a_module_loader_makes_host_functions() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            _: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let function = scope
                .new_function(FunctionOptions::new("seven"), |_: &mut Scope<'_>| {
                    Ok(Value::Int(7))
                })
                .map_err(|_| Value::Undefined)?;
            let holder = scope
                .new_host_object(5_u8, None)
                .map_err(|_| Value::Undefined)?;
            drop(holder);
            let _ = function;
            Ok(ModuleSource::source("export default 1;"))
        }
    }
    let (runtime, context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    let module = context
        .compile_module("import one from 'x'; globalThis.one = one;")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("one").unwrap(), Value::Int(1));
}

// ---- interrupts ----

/// Interrupts `runtime` from another thread after `after`.
fn interrupt_later(runtime: &Runtime, after: std::time::Duration) -> std::thread::JoinHandle<()> {
    let handle = runtime.interrupt_handle();
    std::thread::spawn(move || {
        std::thread::sleep(after);
        handle.interrupt();
    })
}

#[test]
fn a_thread_interrupts_an_endless_loop() {
    let (runtime, context) = runtime();
    let started = std::time::Instant::now();
    let thread = interrupt_later(&runtime, std::time::Duration::from_millis(50));
    assert_eq!(
        context.eval("while (true) {}"),
        Err(RuntimeError::Interrupted)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    thread.join().unwrap();
    // The flag stays set until cleared.
    assert_eq!(context.eval("for (;;) {}"), Err(RuntimeError::Interrupted));
    runtime.interrupt_handle().clear();
    assert_eq!(context.eval("1 + 1").unwrap(), Value::Int(2));
}

#[test]
fn neither_catch_nor_finally_runs_for_an_interrupt() {
    let (runtime, context) = runtime();
    runtime.interrupt_handle().interrupt();
    assert_eq!(
        context.eval("try { while (true) {} } catch (e) { globalThis.caught = true }"),
        Err(RuntimeError::Interrupted)
    );
    assert_eq!(
        context.eval("try { do {} while (true) } finally { globalThis.ran = true }"),
        Err(RuntimeError::Interrupted)
    );
    // An async function's body is not turned into a rejection.
    assert_eq!(
        context.eval("var q = (async () => { while (true) {} })()"),
        Err(RuntimeError::Interrupted)
    );
    // A recursion without loops is interrupted at its calls.
    assert_eq!(
        context.eval("function f() { f(); } try { f() } catch (e) { globalThis.caught = true }"),
        Err(RuntimeError::Interrupted)
    );
    runtime.interrupt_handle().clear();
    assert_eq!(
        context
            .eval("[typeof caught, typeof ran, typeof q].join()")
            .unwrap(),
        string("undefined,undefined,undefined")
    );
    assert!(!runtime.is_job_pending().unwrap());
}

#[test]
fn an_interrupted_executor_leaves_no_rejected_promise() {
    let (runtime, context) = runtime();
    runtime.set_track_rejections(true).unwrap();
    runtime.interrupt_handle().interrupt();
    assert_eq!(
        context.eval("var p = new Promise(() => { while (true) {} })"),
        Err(RuntimeError::Interrupted)
    );
    runtime.interrupt_handle().clear();
    assert!(!runtime.is_job_pending().unwrap());
    assert!(runtime.take_unhandled_rejections().unwrap().is_empty());
    assert_eq!(context.eval("typeof p").unwrap(), string("undefined"));
}

#[test]
fn an_interrupted_job_leaves_the_next_runnable() {
    let (runtime, context) = runtime();
    context
        .eval(
            "Promise.resolve().then(() => { while (true) {} }); \
             Promise.resolve().then(() => { globalThis.second = 2 });",
        )
        .unwrap();
    runtime.interrupt_handle().interrupt();
    assert_eq!(runtime.run_jobs(), Err(RuntimeError::Interrupted));
    runtime.interrupt_handle().clear();
    assert!(runtime.is_job_pending().unwrap());
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("second").unwrap(), Value::Int(2));
}

#[test]
fn a_host_hook_sets_a_deadline() {
    struct Deadline(std::time::Instant);
    impl Host for Deadline {
        fn interrupt(&mut self) -> bool {
            std::time::Instant::now() >= self.0
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
    let runtime = Runtime::with_host(Deadline(deadline), RuntimeOptions::default());
    let context = runtime.context();
    assert_eq!(
        context.eval("var n = 0; while (true) { n++; }"),
        Err(RuntimeError::Interrupted)
    );
    assert!(std::time::Instant::now() >= deadline);
}

#[test]
fn an_interrupt_unwinds_through_a_host_function() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    let seen = Rc::new(RefCell::new(None));
    let record = Rc::clone(&seen);
    context
        .define_function(&global, "spin", 1, move |scope: &mut Scope<'_>| {
            let Value::Object(function) = scope.arg(0) else {
                panic!("a function");
            };
            let function = scope.as_callable(&function)?.expect("callable");
            let result = scope.call(&function, Value::Undefined, &[]);
            *record.borrow_mut() = Some(result.clone());
            result
        })
        .unwrap();
    runtime.interrupt_handle().interrupt();
    assert_eq!(
        context.eval("try { spin(() => { while (true) {} }) } catch (e) { globalThis.caught = 1 }"),
        Err(RuntimeError::Interrupted)
    );
    assert_eq!(*seen.borrow(), Some(Err(RuntimeError::Interrupted)));
    runtime.interrupt_handle().clear();
    assert_eq!(context.eval("typeof caught").unwrap(), string("undefined"));
}

#[test]
fn only_back_edges_poll() {
    let (runtime, _) = runtime();
    let text = runtime
        .disassemble(
            b"var i = 0; while (i < 3) { if (i) break; i++; }",
            "loop.js",
        )
        .unwrap();
    let jumps: Vec<&str> = text
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter(|op| op.starts_with("Jmp"))
        .collect();
    // The `break` jumps forward; the loop's end jumps back.
    assert_eq!(jumps, ["Jmp", "JmpBack"], "{text}");
}

// ---- promises from Rust ----

use quickjs_oxide::engine::api::core::PromiseCapability;

#[test]
fn a_host_function_returns_a_promise_the_embedder_settles() {
    let (runtime, context) = runtime();
    let pending: Rc<RefCell<Vec<PromiseCapability>>> = Rc::default();
    let keep = Rc::clone(&pending);
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "later", 0, move |scope: &mut Scope<'_>| {
            let capability = scope.new_promise()?;
            let promise = capability.promise.clone();
            keep.borrow_mut().push(capability);
            Ok(Value::Object(promise))
        })
        .unwrap();
    context
        .eval(
            "(async () => { globalThis.got = await later(); })(); \
             later().catch(e => { globalThis.caught = e; }); \
             later().then(v => { globalThis.followed = v; });",
        )
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("typeof got").unwrap(), string("undefined"));
    let mut context = context;
    let capabilities = pending.borrow().clone();
    assert_eq!(
        runtime
            .promise_snapshot(&capabilities[0].promise)
            .unwrap()
            .unwrap()
            .state(),
        PromiseState::Pending
    );
    capabilities[0]
        .resolve(&mut context, Value::Int(5))
        .unwrap();
    // Settling twice is a no-op.
    capabilities[0]
        .resolve(&mut context, Value::Int(6))
        .unwrap();
    capabilities[1].reject(&mut context, string("no")).unwrap();
    let thenable = context
        .eval("({ then(resolve) { resolve('via then'); } })")
        .unwrap();
    capabilities[2].resolve(&mut context, thenable).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("got").unwrap(), Value::Int(5));
    assert_eq!(context.eval("caught").unwrap(), string("no"));
    assert_eq!(context.eval("followed").unwrap(), string("via then"));
    let fulfilled = runtime
        .promise_snapshot(&capabilities[0].promise)
        .unwrap()
        .unwrap();
    assert_eq!(fulfilled.state(), PromiseState::Fulfilled);
    assert_eq!(fulfilled.result(), &Value::Int(5));
    assert_eq!(
        runtime
            .promise_snapshot(&capabilities[1].promise)
            .unwrap()
            .unwrap()
            .state(),
        PromiseState::Rejected
    );
}

#[test]
fn promise_then_runs_host_handlers() {
    let (runtime, context) = runtime();
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    let (on_value, on_error) = (Rc::clone(&seen), Rc::clone(&seen));
    let Value::Object(resolved) = context.eval("Promise.resolve(42)").unwrap() else {
        panic!("a promise");
    };
    let chained = context
        .promise_then(
            &resolved,
            move |scope: &mut Scope<'_>| {
                let value = scope.arg(0);
                on_value.borrow_mut().push(format!("value {value:?}"));
                Ok(Value::Int(1))
            },
            move |scope: &mut Scope<'_>| {
                let reason = scope.arg(0);
                on_error.borrow_mut().push(format!("reason {reason:?}"));
                Ok(Value::Undefined)
            },
        )
        .unwrap();
    let Value::Object(rejected) = context.eval("Promise.reject('bad')").unwrap() else {
        panic!("a promise");
    };
    let record = Rc::clone(&seen);
    context
        .promise_then(
            &rejected,
            |_: &mut Scope<'_>| Ok(Value::Undefined),
            move |scope: &mut Scope<'_>| {
                let reason = scope.arg(0);
                record.borrow_mut().push(format!("reason {reason:?}"));
                Ok(Value::Undefined)
            },
        )
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(*seen.borrow(), ["value Int(42)", "reason String(\"bad\")"]);
    let chained = runtime.promise_snapshot(&chained).unwrap().unwrap();
    assert_eq!(chained.result(), &Value::Int(1));
}

#[test]
fn an_unsettled_capability_leaks_nothing() {
    let (runtime, context) = runtime();
    let capability = context.new_promise().unwrap();
    assert_eq!(
        runtime
            .promise_snapshot(&capability.promise)
            .unwrap()
            .unwrap()
            .state(),
        PromiseState::Pending
    );
    runtime.run_gc().unwrap();
    let before = runtime.memory_report().unwrap().objects.live;
    for _ in 0..100 {
        drop(context.new_promise().unwrap());
    }
    runtime.run_gc().unwrap();
    assert_eq!(runtime.memory_report().unwrap().objects.live, before);
}

// ---- native modules ----

#[test]
fn a_defined_module_is_imported_by_name() {
    let (runtime, context) = runtime();
    let add = context
        .new_function(
            FunctionOptions::new("add").length(2),
            |scope: &mut Scope<'_>| {
                let (a, b) = (scope.arg(0), scope.arg(1));
                Ok(Value::number(scope.to_number(&a)? + scope.to_number(&b)?))
            },
        )
        .unwrap();
    context
        .define_module(
            "host:math",
            vec![
                ("add".into(), Value::from(add)),
                ("pi".into(), Value::Float(3.5)),
                ("default".into(), string("the default")),
            ],
        )
        .unwrap();
    let module = context
        .compile_module(
            "import { add, pi } from 'host:math'; import d from 'host:math'; \
             import * as m from 'host:math'; \
             globalThis.result = [add(2, 3), pi, d, Object.keys(m).join()].join('|');",
        )
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(
        context.eval("result").unwrap(),
        string("5|3.5|the default|add,default,pi")
    );
    // A missing name is the usual link-time SyntaxError.
    let module = context
        .compile_module("import { nope } from 'host:math';")
        .unwrap();
    let thrown = match context.execute_module(&module) {
        Err(RuntimeError::Exception(error)) => runtime.print_value(&error).unwrap(),
        Ok(Value::Object(promise)) => {
            runtime.run_jobs().unwrap();
            let snapshot = runtime.promise_snapshot(&promise).unwrap().unwrap();
            runtime.print_value(snapshot.result()).unwrap()
        }
        other => panic!("{other:?}"),
    };
    assert!(thrown.starts_with("SyntaxError"), "{thrown}");
}

#[test]
fn a_loader_returns_a_synthetic_module() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let name_value = Value::String(JsString::try_from_utf8(name).unwrap());
            let seven = scope
                .new_function(FunctionOptions::new("seven"), |_: &mut Scope<'_>| {
                    Ok(Value::Int(7))
                })
                .map_err(|_| Value::Undefined)?;
            Ok(ModuleSource::Synthetic {
                exports: vec![
                    ("name".into(), name_value),
                    ("seven".into(), Value::from(seven)),
                ],
            })
        }
    }
    let (runtime, context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    let module = context
        .compile_module("import { name, seven } from 'native:x'; globalThis.r = name + seven();")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("r").unwrap(), string("native:x7"));
    // Its namespace prints like a compiled module's.
    let module = context
        .compile_module("import * as ns from 'native:y'; globalThis.ns = ns;")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    context
        .compile_module_with_filename(
            "export const name = 'native:y'; export function seven() { return 7; }",
            "compiled:y",
        )
        .unwrap();
    let module = context
        .compile_module("import * as ns from 'compiled:y'; globalThis.compiled = ns;")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    let ns = context.eval("ns").unwrap();
    let compiled = context.eval("compiled").unwrap();
    assert_eq!(
        runtime.print_value(&ns).unwrap(),
        runtime.print_value(&compiled).unwrap()
    );
    assert_eq!(
        context
            .eval("Object.keys(ns).join() + typeof ns.seven")
            .unwrap(),
        string("name,sevenfunction")
    );
}

// ---- buffers ----

use quickjs_oxide::engine::api::core::TypedArrayKind;

fn global(context: &Context, name: &str, value: Value) {
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key(name).unwrap();
    context.set_property(&global, &key, value).unwrap();
}

#[test]
fn buffer_bytes_round_trip() {
    let (_, context) = runtime();
    let bytes: Vec<u8> = (0..1 << 20).map(|index| (index * 7) as u8).collect();
    let buffer = context.new_array_buffer(&bytes).unwrap();
    assert_eq!(context.array_buffer_len(&buffer).unwrap(), Some(1 << 20));
    assert_eq!(context.array_buffer_to_vec(&buffer).unwrap(), bytes);
    let sum = context
        .with_array_buffer_bytes(&buffer, |bytes| {
            bytes.iter().map(|&b| u64::from(b)).sum::<u64>()
        })
        .unwrap();
    assert_eq!(sum, bytes.iter().map(|&b| u64::from(b)).sum::<u64>());
    // A write is seen by a script's view.
    context.write_array_buffer(&buffer, 3, &[200, 201]).unwrap();
    global(&context, "buffer", Value::Object(buffer.clone()));
    assert_eq!(
        context
            .eval("var u = new Uint8Array(buffer); [u[2], u[3], u[4], u[5]].join()")
            .unwrap(),
        string("14,200,201,35")
    );
    // Offsets at and past the end.
    context.write_array_buffer(&buffer, 1 << 20, &[]).unwrap();
    let past = context.write_array_buffer(&buffer, (1 << 20) - 1, &[1, 2]);
    assert!(thrown(&context, past).starts_with("RangeError"));
    // Not a buffer.
    let object = context.new_object().unwrap();
    assert_eq!(context.array_buffer_len(&object).unwrap(), None);
    let not = context.array_buffer_to_vec(&object);
    assert!(thrown(&context, not).starts_with("TypeError"));
}

#[test]
fn a_detached_buffer_throws_quickjs_s_type_error() {
    let (_, context) = runtime();
    let buffer = context.new_array_buffer(&[1, 2, 3]).unwrap();
    context
        .detach_array_buffer(&Value::Object(buffer.clone()))
        .unwrap();
    assert_eq!(context.array_buffer_len(&buffer).unwrap(), None);
    let read = context.array_buffer_to_vec(&buffer);
    assert!(thrown(&context, read).starts_with("TypeError: ArrayBuffer is detached"),);
    let write = context.write_array_buffer(&buffer, 0, &[1]);
    assert!(thrown(&context, write).starts_with("TypeError: ArrayBuffer is detached"));
}

#[test]
fn typed_array_views_report_their_window() {
    let (_, context) = runtime();
    let Value::Object(array) = context
        .eval("new Float64Array(new ArrayBuffer(64), 16, 3)")
        .unwrap()
    else {
        panic!("a typed array");
    };
    let view = context.typed_array_view(&array).unwrap().unwrap();
    assert_eq!(view.kind, TypedArrayKind::Float64);
    assert_eq!((view.byte_offset, view.length), (16, Some(3)));
    assert_eq!(context.array_buffer_len(&view.buffer).unwrap(), Some(64));
    // A length-tracking view on a resizable buffer follows it.
    let Value::Object(tracking) = context
        .eval("var rb = new ArrayBuffer(8, { maxByteLength: 32 }); new Uint16Array(rb, 2)")
        .unwrap()
    else {
        panic!("a typed array");
    };
    assert_eq!(
        context.typed_array_view(&tracking).unwrap().unwrap().length,
        Some(3)
    );
    context.eval("rb.resize(32)").unwrap();
    assert_eq!(
        context.typed_array_view(&tracking).unwrap().unwrap().length,
        Some(15)
    );
    context.eval("rb.resize(1)").unwrap();
    assert_eq!(
        context.typed_array_view(&tracking).unwrap().unwrap().length,
        None
    );
    // A DataView is not a typed array.
    let Value::Object(data_view) = context.eval("new DataView(new ArrayBuffer(4))").unwrap() else {
        panic!("a DataView");
    };
    assert!(context.typed_array_view(&data_view).unwrap().is_none());
    // Made from Rust.
    let buffer = context.new_array_buffer(&[1, 0, 2, 0, 3, 0]).unwrap();
    let made = context
        .new_typed_array(TypedArrayKind::Uint16, &buffer, 2, Some(2))
        .unwrap();
    global(&context, "made", Value::Object(made));
    assert_eq!(context.eval("[...made].join()").unwrap(), string("2,3"));
}

#[test]
fn a_shared_buffer_round_trips() {
    let (_, context) = runtime();
    let Value::Object(shared) = context
        .eval("var s = new SharedArrayBuffer(4); new Uint8Array(s).set([9, 8, 7, 6]); s")
        .unwrap()
    else {
        panic!("a SharedArrayBuffer");
    };
    assert_eq!(context.array_buffer_to_vec(&shared).unwrap(), [9, 8, 7, 6]);
    context.write_array_buffer(&shared, 1, &[1]).unwrap();
    assert_eq!(
        context
            .with_array_buffer_bytes(&shared, <[u8]>::to_vec)
            .unwrap(),
        [9, 1, 7, 6]
    );
    assert_eq!(context.eval("new Uint8Array(s)[1]").unwrap(), Value::Int(1));
}

// ---- conversions ----

use quickjs_oxide::engine::api::core::{CallableRef, FromJs, IntoJs, ObjectRef};

#[test]
fn strings_cross_the_boundary_in_every_representation() {
    let (_, context) = runtime();
    let global = context.global_object().unwrap();
    // Each string comes in as a `JsString` and goes back out unchanged.
    context
        .define_function(&global, "echo", 1, |_: &mut Scope<'_>, s: JsString| Ok(s))
        .unwrap();
    context
        .define_function(&global, "lossy", 1, |_: &mut Scope<'_>, s: String| Ok(s))
        .unwrap();
    let cases = [
        ("ASCII", "'plain'", "plain"),
        ("Latin-1", "'caf\\u00e9'", "caf\u{e9}"),
        ("wide", "'\\u4e2d\\u6587'", "\u{4e2d}\u{6587}"),
        ("a pair", "'\\ud83d\\ude00'", "\u{1f600}"),
        ("a lone surrogate", "'a\\ud800b'", "a\u{fffd}b"),
        ("a rope", "'x'.repeat(600) + 'y'.repeat(600)", ""),
        ("empty", "''", ""),
    ];
    for (name, source, utf8) in cases {
        assert_eq!(
            context
                .eval(&format!("var s = {source}; echo(s) === s"))
                .unwrap(),
            Value::Bool(true),
            "{name}"
        );
        if name == "a rope" {
            assert_eq!(
                text(&context.eval("lossy(s)").unwrap()),
                "x".repeat(600) + &"y".repeat(600)
            );
        } else {
            assert_eq!(text(&context.eval("lossy(s)").unwrap()), utf8, "{name}");
        }
    }
    // A string the embedder made, in each representation, read by a script.
    let long = JsString::try_from_utf8(&"x".repeat(600)).unwrap();
    for (string, length) in [
        (long.try_concat(&long).unwrap(), 1200),
        (JsString::from_static("plain"), 5),
        (JsString::try_from_utf8("caf\u{e9}").unwrap(), 4),
        (JsString::try_from_utf16([0x4e2d, 0xd800]).unwrap(), 2),
    ] {
        let key = context.runtime().intern_property_key("given").unwrap();
        context
            .set_property(&global, &key, Value::String(string.clone()))
            .unwrap();
        assert_eq!(context.eval("given.length").unwrap(), Value::Int(length));
        assert_eq!(context.eval("given").unwrap(), Value::String(string));
    }
}

#[test]
fn typed_host_functions_convert_their_arguments_and_result() {
    let (_, context) = runtime();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "add", 2, |_: &mut Scope<'_>, a: f64, b: f64| {
            Ok(a + b)
        })
        .unwrap();
    assert_eq!(context.eval("add(2, '3')").unwrap(), Value::Int(5));
    // A missing argument converts `undefined`.
    assert_eq!(
        context.eval("Number.isNaN(add(1))").unwrap(),
        Value::Bool(true)
    );
    context
        .define_function(
            &global,
            "eight",
            8,
            |_: &mut Scope<'_>,
             a: i32,
             b: u32,
             c: f64,
             d: bool,
             e: String,
             f: Option<i32>,
             g: Vec<i32>,
             h: JsString| {
                Ok(format!(
                    "{a}|{b}|{c}|{d}|{e}|{f:?}|{g:?}|{}",
                    h.to_utf8_lossy()
                ))
            },
        )
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("eight(-1.9, -1, '2.5', 0, 7, undefined, [1, '2', 3.7], {})")
                .unwrap()
        ),
        "-1|4294967295|2.5|false|7|None|[1, 2, 3]|[object Object]"
    );
    // A conversion that throws is the script's error.
    assert_eq!(
        text(
            &context
                .eval("try { add(Symbol()) } catch (e) { e.message }")
                .unwrap()
        ),
        "cannot convert symbol to number"
    );
    assert_eq!(
        text(
            &context
                .eval("try { eight(0, 0, 0, 0, Symbol()) } catch (e) { e.message }")
                .unwrap()
        ),
        "cannot convert symbol to string"
    );
    assert_eq!(
        text(
            &context
                .eval("try { eight(0, 0, 0, 0, '', 0, 5) } catch (e) { e.name + ': ' + e.message }")
                .unwrap()
        ),
        "TypeError: not an object"
    );
}

#[test]
fn from_js_follows_the_specification_s_conversions() {
    let (_, mut context) = runtime();
    let js = &mut context;
    assert_eq!(i32::from_js(js, Value::Float(f64::NAN)).unwrap(), 0);
    assert_eq!(i32::from_js(js, Value::Float(4294967297.5)).unwrap(), 1);
    assert_eq!(
        i32::from_js(js, Value::Float(2147483648.0)).unwrap(),
        i32::MIN
    );
    assert_eq!(u32::from_js(js, Value::Int(-2)).unwrap(), u32::MAX - 1);
    assert_eq!(u32::from_js(js, Value::Float(f64::INFINITY)).unwrap(), 0);
    assert!(f64::from_js(js, string("x")).unwrap().is_nan());
    assert!(!bool::from_js(js, string("")).unwrap());
    assert!(bool::from_js(js, Value::Float(-1.0)).unwrap());
    // A lone surrogate becomes U+FFFD in a Rust string, and stays in a
    // JsString.
    let lone = js.eval("'a\\uD800b'").unwrap();
    assert_eq!(String::from_js(js, lone.clone()).unwrap(), "a\u{fffd}b");
    assert_eq!(
        JsString::from_js(js, lone).unwrap().utf16_units().count(),
        3
    );
    // A sparse array's holes read as undefined.
    let sparse = js.eval("[1, , 3]").unwrap();
    assert_eq!(
        Vec::<Option<i32>>::from_js(js, sparse).unwrap(),
        [Some(1), None, Some(3)]
    );
    let array_like = js.eval("({ length: 2, 0: 'a', 1: 'b' })").unwrap();
    assert_eq!(Vec::<String>::from_js(js, array_like).unwrap(), ["a", "b"]);
    assert_eq!(Option::<f64>::from_js(js, Value::Null).unwrap(), None);
    assert_eq!(
        Option::<f64>::from_js(js, Value::Int(0)).unwrap(),
        Some(0.0)
    );
    // Objects and callables.
    let object = js.eval("({})").unwrap();
    assert!(ObjectRef::from_js(js, object.clone()).is_ok());
    assert!(matches!(
        CallableRef::from_js(js, object),
        Err(RuntimeError::Exception(_))
    ));
    let function = js.eval("(function () {})").unwrap();
    assert!(CallableRef::from_js(js, function).is_ok());
    assert!(matches!(
        ObjectRef::from_js(js, Value::Int(1)),
        Err(RuntimeError::Exception(_))
    ));
    // A host datum, and a value of another type.
    let host = js
        .new_host_object(Counter(std::cell::Cell::new(3)), None)
        .unwrap();
    let counter = Rc::<Counter>::from_js(js, Value::Object(host.clone())).unwrap();
    assert_eq!(counter.0.get(), 3);
    let Err(RuntimeError::Exception(error)) = Rc::<String>::from_js(js, Value::Object(host)) else {
        panic!("a wrong host type converted");
    };
    let message = js.runtime().print_value(&error).unwrap();
    assert!(
        message.starts_with("TypeError: String object expected"),
        "{message}"
    );
}

#[test]
fn into_js_makes_javascript_values() {
    let (_, mut context) = runtime();
    let js = &mut context;
    assert_eq!(().into_js(js).unwrap(), Value::Undefined);
    assert_eq!(true.into_js(js).unwrap(), Value::Bool(true));
    assert_eq!(7_i32.into_js(js).unwrap(), Value::Int(7));
    assert_eq!(u32::MAX.into_js(js).unwrap(), Value::Float(4294967295.0));
    assert_eq!(2.0_f64.into_js(js).unwrap(), Value::Int(2));
    assert_eq!("s".into_js(js).unwrap(), string("s"));
    assert_eq!(String::from("t").into_js(js).unwrap(), string("t"));
    assert_eq!(None::<i32>.into_js(js).unwrap(), Value::Undefined);
    assert_eq!(Some(1).into_js(js).unwrap(), Value::Int(1));
    let array = vec![Some(1), None].into_js(js).unwrap();
    assert_eq!(
        js.runtime().print_value(&array).unwrap(),
        "[ 1, undefined ]"
    );
    let failed: Result<i32, RuntimeError> = Err(RuntimeError::Invariant("x"));
    assert_eq!(failed.into_js(js), Err(RuntimeError::Invariant("x")));
}

mod typescript_direct {
    use quickjs_oxide::engine::api::core::{
        CompileOptions, EvalOptions, Runtime, RuntimeError, Value,
    };

    fn format_err(runtime: &Runtime, err: &RuntimeError) -> String {
        match err {
            RuntimeError::Exception(v) => {
                String::from_utf8_lossy(&runtime.qjs_print_value_bytes(v).unwrap_or_default())
                    .into_owned()
            }
            other => format!("{other}"),
        }
    }

    #[test]
    fn direct_typescript_executes_types_generics_classes_and_enums() {
        let runtime = Runtime::new();
        let context = runtime.context();

        let source = r#"
            declare const AMBIENT_IGNORED: number;
            interface Identifiable {
                readonly id: number;
            }
            type Mode = "fast" | "safe" | 0;
            const enum Op {
                Add = 10,
                Sub = -3,
                Tag = "ok",
            }
            enum Status {
                Idle,
                Active = 5,
                Done,
            }

            function identity<T, U = string>(value: T, _unused?: U): T {
                return value!;
            }

            const arrowAdd = (a: number, b: number = 2): number => (a + b) as number;
            const genericArrow = <T extends number>(x: T): number => x * 2;

            class Counter<T extends Identifiable> implements Identifiable {
                public readonly id: number;
                private count: number = 0;
                declare ghostField: string;

                constructor(public seed: number) {
                    this.id = seed;
                    this.count = seed;
                }

                public bump(this: Counter<T>, delta: number): number {
                    this.count = this.count + delta;
                    return this.count;
                }
            }

            const c: Counter<Identifiable> = new Counter<Identifiable>(3);
            const mode = "fast" satisfies Mode;
            const total: number =
                identity<number>(Op.Add) +
                Op.Sub +
                arrowAdd(4) +
                genericArrow(5) +
                c.bump(2) +
                Status.Idle +
                Status.Active +
                Status.Done;
            `${Op.Tag}:${mode}:${total}`
        "#;

        let value = context
            .eval_with_options(source, &EvalOptions::new("app.ts"))
            .unwrap_or_else(|e| panic!("TS failed: {}", format_err(&runtime, &e)));
        let Value::String(text) = value else {
            panic!("expected string result, got {value:?}");
        };
        assert_eq!(text.to_utf8_lossy(), "ok:fast:39");
    }

    #[test]
    fn const_enum_inlines_to_load_int_without_get_field_or_object_alloc() {
        let runtime = Runtime::new();
        let source = br#"
            const enum Flags {
                Read = 1,
                Write = 2,
                Exec = 4,
            }
            function mask(): number {
                return Flags.Read | Flags.Write | Flags.Exec;
            }
            mask();
        "#;
        let disasm = runtime
            .disassemble_with_options(source, &CompileOptions::new("<eval>").typescript())
            .expect("disassemble TypeScript");
        assert!(
            !disasm.contains("GetField"),
            "expected const enum member accesses to inline without GetField:\n{disasm}"
        );
    }

    #[test]
    fn interface_guided_four_field_perceus_reuse_eliminates_allocations() {
        let runtime = Runtime::new();
        let context = runtime.context();
        let source = br#"
            interface Particle {
                x: number;
                y: number;
                vx: number;
                vy: number;
            }

            function stepParticle(p: Particle, dt: number): Particle {
                return {
                    x: p.x + p.vx * dt,
                    y: p.y + p.vy * dt,
                    vx: p.vx,
                    vy: p.vy - dt,
                };
            }

            function simulate(steps: number): number {
                let p: Particle = { x: 0, y: 0, vx: 2, vy: 100 };
                for (let i: number = 0; i < steps; i = i + 1) {
                    p = stepParticle(p, 1);
                }
                return p.x + p.y + p.vx + p.vy;
            }
            simulate(1500)
        "#;

        let disasm = runtime
            .disassemble(source, "physics.ts")
            .expect("disassemble physics.ts");
        assert!(
            disasm.contains("ReusePackedStruct"),
            "expected 4-field Particle interface to emit ReusePackedStruct:\n{disasm}"
        );
        assert!(
            disasm.contains("NewPackedStruct") && disasm.contains("GetPackedSlot"),
            "expected Particle interface to emit NewPackedStruct and GetPackedSlot:\n{disasm}"
        );
        assert!(
            disasm.contains("CallPerceus"),
            "expected simulate() to call stepParticle via CallPerceus:\n{disasm}"
        );

        let before = runtime.memory_report().unwrap();
        let result = context
            .eval_bytes_with_filename(source, "physics.ts")
            .expect("run physics.ts");
        let after = runtime.memory_report().unwrap();
        assert_eq!(result, Value::Int(-972648));
        if !Runtime::GC_STRESS_AVAILABLE {
            assert_eq!(after.gc.collections, before.gc.collections);
            assert!(
                after.objects.live < before.objects.live + 25,
                "expected 4-field Particle reuse (< +25 live objects across 1,500 steps), got {} -> {}",
                before.objects.live,
                after.objects.live
            );
        }
    }

    #[test]
    fn typescript_module_strips_type_only_imports_and_exports() {
        let runtime = Runtime::new();
        let context = runtime.context();
        let module_src = br#"
            import type { NonExistentType } from "./does-not-exist-at-runtime.mts";
            export interface Vec2 { x: number; y: number; }
            export type Scalar = number;
            export const answer: Scalar = 42;
        "#;
        let compiled = context
            .compile_module_bytes_with_options(module_src, &CompileOptions::new("mod.mts"))
            .expect("compile .mts module without loading type-only import");
        let _ = context
            .execute_module(&compiled)
            .expect("execute .mts module without missing-file error");
    }

    #[test]
    fn plain_javascript_rejects_typescript_annotations() {
        let runtime = Runtime::new();
        let context = runtime.context();
        let err = context
            .eval_with_filename("let x: number = 1;", "plain.js")
            .expect_err("plain .js must reject TypeScript syntax");
        let text = format_err(&runtime, &err);
        assert!(
            text.contains("SyntaxError"),
            "expected SyntaxError on plain .js, got {text}"
        );
    }

    #[test]
    fn direct_ts_supports_param_props_overloads_and_unlabeled_optional_tuples() {
        let ts_src = r#"
            const enum Bias {
                Neg = -7,
            }
            function decode(x: string): { n: number };
            function decode(x: number): { n: number };
            function decode(x: string | number): { n: number } {
                return { n: typeof x === "string" ? x.length : x };
            }
            class Base {
                constructor(public x: number, protected y: number = 4) {}
            }
            class Sub extends Base {
                constructor(x: number);
                constructor(x: number, y: number, z?: number);
                constructor(x: number, y: number = 4, private readonly z: number = 5) {
                    super(x as number, y);
                }
                sum([a = 1, b = 2]: [number?, number?]): number {
                    return this.x + this.y + this.z + a + b - Bias.Neg;
                }
            }
            const inst = new Sub(10);
            `${inst.x}:${inst.sum([3])}:${decode("hello").n}`
        "#;

        let rt = Runtime::new();
        let cx = rt.context();
        let val = cx
            .eval_with_options(ts_src, &EvalOptions::new("check.ts"))
            .unwrap_or_else(|e| panic!("direct TS failed: {}", format_err(&rt, &e)));
        let Value::String(s) = val else {
            panic!("expected string from direct TS, got {val:?}");
        };
        assert_eq!(s.to_utf8_lossy(), "10:31:5");
    }

    #[test]
    fn packed_struct_memory_density_and_zero_ic() {
        let ts_source = br#"
            interface Vec3 { x: number; y: number; z: number; }
            interface Entity { id: number; x: number; y: number; active: boolean; tag: number; }

            function buildAndSum(n: number): number {
                const vecs: Vec3[] = [];
                const ents: Entity[] = [];
                for (let i: number = 0; i < n; i = i + 1) {
                    vecs.push({ x: i, y: i * 2, z: i * 3 });
                    ents.push({ id: i, x: i + 0.5, y: i - 0.5, active: (i & 1) === 0, tag: i * 7 });
                }
                let sum: number = 0;
                for (let i: number = 0; i < n; i = i + 1) {
                    const v: Vec3 = vecs[i];
                    const e: Entity = ents[i];
                    sum = sum + v.x + v.y + v.z + e.id + e.x + e.y + (e.active ? e.tag : 0);
                }
                (globalThis as any).__keep = [vecs, ents];
                return sum;
            }
            buildAndSum(4000)
        "#;

        let js_source = br#"
            function buildAndSum(n) {
                const vecs = [];
                const ents = [];
                for (let i = 0; i < n; i = i + 1) {
                    vecs.push({ x: i, y: i * 2, z: i * 3 });
                    ents.push({ id: i, x: i + 0.5, y: i - 0.5, active: (i & 1) === 0, tag: i * 7 });
                }
                let sum = 0;
                for (let i = 0; i < n; i = i + 1) {
                    const v = vecs[i];
                    const e = ents[i];
                    sum = sum + v.x + v.y + v.z + e.id + e.x + e.y + (e.active ? e.tag : 0);
                }
                globalThis.__keep = [vecs, ents];
                return sum;
            }
            buildAndSum(4000)
        "#;

        let ts_rt = Runtime::new();
        let disasm = ts_rt
            .disassemble(ts_source, "density.ts")
            .expect("disassemble density.ts");
        assert!(
            disasm.contains("NewPackedStruct") && disasm.contains("GetPackedSlot"),
            "expected NewPackedStruct and GetPackedSlot in density.ts:\n{disasm}"
        );
        let ts_res = ts_rt
            .context()
            .eval_bytes_with_filename(ts_source, "density.ts")
            .expect("run density.ts");
        let ts_mem = ts_rt.memory_report().unwrap();

        let js_rt = Runtime::new();
        let js_res = js_rt
            .context()
            .eval_bytes_with_filename(js_source, "density.js")
            .expect("run density.js");
        let js_mem = js_rt.memory_report().unwrap();

        assert_eq!(ts_res, js_res);
        assert!(
            ts_mem.packed.live >= 8000,
            "expected >= 8000 live packed structs, got {}",
            ts_mem.packed.live
        );
        let ts_struct_bytes =
            ts_mem.objects.used_bytes + ts_mem.values.used_slots * 8 + ts_mem.packed.used_bytes;
        let js_struct_bytes = js_mem.objects.used_bytes + js_mem.values.used_slots * 8;
        assert!(
            ts_struct_bytes * 100 < js_struct_bytes * 65,
            "expected >= 35% object+slot+packed live-byte savings for typed TS vs JS: ts={ts_struct_bytes}B, js={js_struct_bytes}B (ts_packed={}B)",
            ts_mem.packed.used_bytes
        );
    }

    #[test]
    fn packed_struct_cold_inflation_preserves_identity_and_full_ecma262() {
        let runtime = Runtime::new();
        let context = runtime.context();
        let source = br#"
            interface Vec3 { x: number; y: number; z: number; }
            interface Point2D { x: number; y: number; }

            function read2D(p: Point2D): number {
                return p.x * 10 + p.y;
            }

            function run(): string {
                const a: Vec3 = { x: 1, y: 2, z: 3 };
                const b: Vec3 = { x: 4, y: 5, z: 6 };
                const c: Vec3 = { x: 7, y: 8, z: 9 };
                const d: Vec3 = { x: 10, y: 20, z: 30 };

                if (typeof a !== "object") return "fail-typeof";
                if (!(a instanceof Object)) return "fail-instanceof";
                if (Object.getPrototypeOf(a) !== Object.prototype) return "fail-proto";
                if (Object.isFrozen(a) || Object.isSealed(a) || !Object.isExtensible(a)) return "fail-flags";
                if (JSON.stringify(a) !== '{"x":1,"y":2,"z":3}') return "fail-json";
                const { x, y, z } = a;
                if (x !== 1 || y !== 2 || z !== 3) return "fail-destructure";
                if (Object.keys(a).join(",") !== "x,y,z") return "fail-keys";
                if (Object.values(a).join(",") !== "1,2,3") return "fail-values";
                if (Object.entries(a).map((e: any) => e[0] + ":" + e[1]).join(",") !== "x:1,y:2,z:3") return "fail-entries";
                const spread = { ...a, z: 99 };
                if (spread.x !== 1 || spread.y !== 2 || spread.z !== 99) return "fail-spread";
                if (read2D(a as any) !== 12) return "fail-subtype";

                const map = new Map();
                const wm = new WeakMap();
                map.set(a, "alpha");
                wm.set(a, "weak-alpha");
                const refA = a;

                (a as any).x = "not-a-number";
                if (a !== refA) return "fail-identity-type";
                if (a.x !== ("not-a-number" as any) || a.y !== 2 || a.z !== 3) return "fail-inflated-read";
                if (map.get(a) !== "alpha" || wm.get(a) !== "weak-alpha") return "fail-map-after-inflate";

                (a as any).extra = 42;
                if (Object.keys(a).join(",") !== "x,y,z,extra") return "fail-extra-keys";
                delete (a as any).y;
                if ("y" in a || a.y !== undefined) return "fail-delete";
                Object.defineProperty(a, "z", { get() { return 777; } });
                if (a.z !== 777) return "fail-getter";

                const frozen = Object.freeze(b);
                if (frozen !== b || !Object.isFrozen(b) || !Object.isSealed(b) || Object.isExtensible(b)) {
                    return "fail-freeze";
                }

                (c as any).tag = "proto";
                const child = Object.create(c);
                if (Object.getPrototypeOf(child) !== c) return "fail-proto-identity";
                if (child.x !== 7 || child.tag !== "proto") return "fail-proto-lookup";

                const prox = new Proxy(d, {
                    get(target: any, prop: any) {
                        return prop === "x" ? target.x * 100 : target[prop];
                    },
                });
                if (prox.x !== 1000 || prox.y !== 20) return "fail-proxy";

                let fk = "";
                for (const k in d) fk += k;
                if (fk !== "xyz") return "fail-for-in";
                const assigned = Object.assign({}, d);
                if (assigned.x !== 10 || assigned.y !== 20 || assigned.z !== 30) return "fail-assign";

                return "ok";
            }
            run()
        "#;
        let result = context
            .eval_bytes_with_filename(source, "inflate.ts")
            .expect("run inflate.ts");
        let Value::String(s) = result else {
            panic!("expected string result, got {result:?}");
        };
        assert_eq!(s.to_utf8_lossy(), "ok");
    }

    #[test]
    fn tree_perceus_nested_state_zero_alloc_and_shared_fallback() {
        let runtime = Runtime::new();
        let context = runtime.context();
        let source = br#"
            interface User {
                x: number;
                y: number;
                score: number;
            }
            interface AppState {
                tick: number;
                user: User;
            }

            function bumpScore(state: AppState): AppState {
                return {
                    ...state,
                    tick: state.tick + 1,
                    user: {
                        ...state.user,
                        score: state.user.score + 1,
                    },
                };
            }

            function readScore(state: AppState): number {
                const u = state.user;
                return u.x + u.y + u.score;
            }

            function run(n: number): number {
                let state: AppState = { tick: 0, user: { x: 1, y: 2, score: 0 } };
                let total: number = 0;
                for (let i: number = 0; i < n; i = i + 1) {
                    state = bumpScore(state);
                    total = total + readScore(state);
                }
                return state.tick * 1000 + state.user.score + (total > 0 ? 1 : 0);
            }

            function testSharedFallback(): string {
                let state: AppState = { tick: 10, user: { x: 1, y: 2, score: 5 } };
                const snap: AppState = state;
                const next: AppState = bumpScore(state);
                if (snap.tick !== 10 || snap.user.score !== 5) return "mutated-snap";
                if (next.tick !== 11 || next.user.score !== 6) return "bad-next";
                return "ok";
            }

            testSharedFallback() + ":" + run(20000)
        "#;

        let disasm = runtime
            .disassemble(source, "nested_tree.ts")
            .expect("disassemble nested_tree.ts");
        assert!(
            disasm.contains("TakeUniqueSlot")
                && disasm.contains("ReuseSpreadLit")
                && disasm.contains("GetPackedSlot")
                && disasm.contains("NewPackedStruct")
                && disasm.contains("CallPerceus"),
            "expected Tree-Perceus opcodes in nested_tree.ts:\n{disasm}"
        );

        let before = runtime.memory_report().unwrap();
        let result = context
            .eval_bytes_with_filename(source, "nested_tree.ts")
            .expect("run nested_tree.ts");
        let after = runtime.memory_report().unwrap();
        let Value::String(s) = result else {
            panic!("expected string result, got {result:?}");
        };
        assert_eq!(s.to_utf8_lossy(), "ok:20020001");

        if !Runtime::GC_STRESS_AVAILABLE {
            assert_eq!(
                after.gc.collections, before.gc.collections,
                "expected 0 GC collections across 20,000 nested state updates"
            );
            assert!(
                after.objects.live < before.objects.live + 30,
                "expected zero-alloc nested updates (objects {} -> {})",
                before.objects.live,
                after.objects.live
            );
            assert!(
                after.packed.live < before.packed.live + 20,
                "expected zero-alloc nested updates (packed {} -> {})",
                before.packed.live,
                after.packed.live
            );
        }
    }

    #[test]
    fn local_plain_literal_sroa_zero_alloc_and_var_tdz() {
        let runtime = Runtime::new();
        let context = runtime.context();
        let source = br#"
            function kernel(n) {
                let acc = 0;
                for (let i = 0; i < n; i = i + 1) {
                    const d = { x: i + 1, y: i + 2, z: i + 3 };
                    acc = acc + d.x + d.y + d.z;
                }
                return acc;
            }
            function varBeforeInit(cond) {
                if (cond) {
                    return o.x;
                }
                var o = { x: 42 };
                return o.x;
            }
            let threw = false;
            try {
                varBeforeInit(true);
            } catch (e) {
                threw = e instanceof TypeError;
            }
            if (!threw || varBeforeInit(false) !== 42) {
                throw new Error("var TDZ/dominance broken");
            }
            kernel(20000)
        "#;

        let disasm = runtime
            .disassemble(source, "sroa.js")
            .expect("disassemble sroa.js");
        assert!(
            !disasm.contains("NewObjectLit") || disasm.matches("NewObjectLit").count() <= 1,
            "expected SROA to eliminate NewObjectLit in kernel():\n{disasm}"
        );

        let before = runtime.memory_report().unwrap();
        let result = context
            .eval_bytes_with_filename(source, "sroa.js")
            .expect("run sroa.js");
        let after = runtime.memory_report().unwrap();
        assert_eq!(result, Value::Int(600_090_000));
        if !Runtime::GC_STRESS_AVAILABLE {
            assert_eq!(after.gc.collections, before.gc.collections);
            assert!(
                after.objects.live < before.objects.live + 25,
                "expected 0 loop object allocations under SROA: {} -> {}",
                before.objects.live,
                after.objects.live
            );
        }
    }

    fn eval_printed(filename: &str, source: &str, perceus: bool) -> Result<String, String> {
        let runtime = Runtime::new();
        let context = runtime.context();
        let options = EvalOptions::new(filename).with_perceus(perceus);
        match context.eval_with_options(source, &options) {
            Ok(value) => {
                runtime
                    .run_jobs()
                    .map_err(|e| format!("jobs error: {e:?}"))?;
                runtime
                    .print_value(&value)
                    .map_err(|e| format!("print error: {e:?}"))
            }
            Err(RuntimeError::Exception(exc)) => {
                let msg = runtime
                    .print_value(&exc)
                    .unwrap_or_else(|_| format!("{exc:?}"));
                Err(format!("Exception({msg})"))
            }
            Err(other) => Err(format!("RuntimeError({other:?})")),
        }
    }

    fn assert_perceus_on_off_equal(filename: &str, source: &str) -> String {
        let on = eval_printed(filename, source, true);
        let off = eval_printed(filename, source, false);
        assert_eq!(
            on, off,
            "Perceus ON vs OFF semantic drift in {filename}:\n  ON:  {on:?}\n  OFF: {off:?}"
        );
        on.expect("expected normal completion")
    }

    #[test]
    fn perceus_concat_n_single_operand_and_sroa_across_calls() {
        // 1. Regression for pure-JS `ConcatN (c=1)` UAF: a 1-part template literal
        //    on an existing string returns the original string without fresh allocation.
        let concat_src = r#"
            function makeKey(prefix, n) {
                let out = "";
                const shared = prefix + "_" + n;
                for (let i = 0; i < 64; i++) {
                    const tmp = `${shared}`;
                    out = tmp;
                }
                return shared + ":" + out;
            }
            const kept = [];
            for (let i = 0; i < 32; i++) {
                kept.push(makeKey("hello_world", i));
            }
            kept[0] + "|" + kept[31]
        "#;
        let out = assert_perceus_on_off_equal("concat_n_uaf.js", concat_src);
        assert_eq!(
            out,
            "\"hello_world_0:hello_world_0|hello_world_31:hello_world_31\""
        );

        // 2. Regression for SROA / parking registers placed inside overlapping call windows:
        //    live SROA'd fields must survive arbitrary nested calls with many arguments.
        let sroa_call_src = r#"
            function leaf(a, b, c, d, e, f) {
                return a + b * 2 + c * 3 + d * 4 + e * 5 + f * 6;
            }
            function mid(x, y) {
                const t = { p: x + 1, q: y + 2 };
                const r = leaf(t.p, t.q, x, y, x - y, x + y);
                return r + t.p * 10 + t.q * 100;
            }
            function driver(n) {
                let sum = 0;
                for (let i = 0; i < n; i++) {
                    const d = { x: i + 1, y: i + 2, z: i + 3 };
                    const m = mid(d.x, d.y);
                    sum += d.x + d.y + d.z + m;
                }
                return sum;
            }
            driver(50)
        "#;
        assert_perceus_on_off_equal("sroa_calls.js", sroa_call_src);
    }

    #[test]
    fn packed_struct_polymorphic_get_slot_and_weakref() {
        // Regression for polymorphic `GetPackedSlot (is_prim=1)` reading an `Any` field
        // holding a unique `PackedStruct`, plus native-call `cx.heap.has_unique()` saturation
        // (WeakRef / WeakMap).
        let src = r#"
            interface NumBox { a: number; }
            interface AnyBox { a: any; }
            interface Inner { v: number; }

            function readA(o: NumBox): any {
                return o.a;
            }

            function run(): string {
                const numBox: NumBox = { a: 42 };
                const inner: Inner = { v: 99 };
                const anyBox: AnyBox = { a: inner };
                // Polymorphic call passes `AnyBox` to a function lowered with `GetPackedSlot (is_prim=1)`.
                const leaked = readA(anyBox as any);
                const wr = new WeakRef(leaked);
                const wm = new WeakMap();
                wm.set(leaked, "tag");
                const extra: NumBox = { a: 1 };
                // Force allocations & let `anyBox` die while `leaked` is still held via WeakRef/WeakMap.
                let acc = readA(numBox) + readA(extra);
                for (let i = 0; i < 64; i++) {
                    const tmp: Inner = { v: i };
                    acc += tmp.v;
                }
                return [leaked.v, wr.deref()?.v, wm.get(leaked), acc].join(",");
            }
            run()
        "#;
        let out = assert_perceus_on_off_equal("poly_get_slot.ts", src);
        assert_eq!(out, "\"99,99,tag,2059\"");
    }

    #[test]
    fn packed_struct_mega_ic_and_fast_reuse_differential() {
        let src = r#"
            interface Pair { a: number; b: number; }
            interface ReorderedPair { b: number; extra: boolean; a: number; }
            class ClassPair {
                a: number;
                b: number;
                constructor(a: number, b: number) { this.a = a; this.b = b; }
            }

            function sumPair(p: Pair): number {
                return p.a + p.b;
            }

            function stepPair(p: Pair, d: number): Pair {
                return { a: p.a + d, b: p.b + d * 2 };
            }

            function run(): string {
                const packed: Pair = { a: 1, b: 2 };
                const reordered: ReorderedPair = { b: 20, extra: true, a: 10 };
                const cls = new ClassPair(100, 200);
                const plain: any = Object.assign(Object.create(Object.prototype), { a: 7, b: 8 });
                let log = 0;
                for (let i = 0; i < 8; i++) {
                    log += sumPair(packed) + sumPair(reordered) + sumPair(cls) + sumPair(plain);
                }
                // Transition `plain` to dictionary mode via `delete`, then install an accessor on `cls`.
                delete plain.a;
                plain.a = 70;
                let getterHits = 0;
                Object.defineProperty(cls, "a", {
                    get() { getterHits++; return 500; },
                    configurable: true,
                });
                const proxy = new Proxy({ a: 3, b: 4 }, {
                    get(t, k, r) {
                        const v = Reflect.get(t, k, r);
                        return typeof v === "number" ? v * 10 : v;
                    }
                });
                const afterInvalidation = sumPair(plain) + sumPair(cls) + sumPair(proxy);

                // Exercise `ReusePackedStruct` both via `CallPerceus` and via dynamic `Call` on shared alias.
                let cur: Pair = { a: 5, b: 6 };
                for (let i = 0; i < 16; i++) {
                    cur = stepPair(cur, 1);
                }
                const sharedSnap = cur;
                const dynFns = [stepPair];
                const nextFromShared = dynFns[0]!(cur, 100);
                return [
                    log,
                    afterInvalidation,
                    getterHits,
                    sharedSnap.a,
                    sharedSnap.b,
                    nextFromShared.a,
                    nextFromShared.b,
                ].join(",");
            }
            run()
        "#;
        let out = assert_perceus_on_off_equal("mega_ic_and_fast_reuse.ts", src);
        assert_eq!(out, "\"2784,848,1,21,38,121,238\"");
    }

    #[test]
    fn tree_perceus_nested_spread_eval_order_and_shared_child() {
        // Regression for Tree-Perceus nested spread evaluation order and shared-child snapshot:
        // 1) Shared `s.user` with unique `s` must NOT mutate the shared child.
        // 2) Override expressions must observe `s.user` BEFORE any destructive detachment,
        //    and side effects / getters / exceptions must execute in strict ECMA-262 order.
        let src = r#"
            interface User { score: number; name: string; }
            interface State { tick: number; user: User; }

            const log: string[] = [];

            function bump(s: State, delta: number): State {
                return {
                    ...s,
                    tick: (log.push("tick:" + s.user.score), s.tick + 1),
                    user: {
                        ...s.user,
                        score: (log.push("score:" + s.user.score), s.user.score + delta),
                    },
                };
            }

            function run(): string {
                // Case A: unique parent + shared child
                const sharedUser: User = { score: 10, name: "alice" };
                const s1: State = { tick: 1, user: sharedUser };
                const r1 = bump(s1, 5);

                // Case B: shared parent
                const s2: State = { tick: 2, user: { score: 20, name: "bob" } };
                const snap2 = s2;
                const r2 = bump(s2, 7);

                // Case C: getter on `user` property (non-packed exotic/accessor)
                let getterCount = 0;
                const s3: any = {
                    tick: 3,
                    get user() {
                        getterCount++;
                        log.push("get-user:" + getterCount);
                        return { score: 30 + getterCount, name: "carol" };
                    },
                };
                const r3 = bump(s3, 1);

                // Case D: unique tree hot loop
                let cur: State = { tick: 0, user: { score: 0, name: "loop" } };
                for (let i = 0; i < 100; i++) {
                    cur = bump(cur, 1);
                }

                return JSON.stringify({
                    sharedScore: sharedUser.score,
                    r1: [r1.tick, r1.user.score, r1.user.name],
                    snap2: [snap2.tick, snap2.user.score],
                    r2: [r2.tick, r2.user.score],
                    r3: [r3.tick, r3.user.score, getterCount],
                    cur: [cur.tick, cur.user.score],
                    logHead: log.slice(0, 12),
                });
            }
            run()
        "#;
        assert_perceus_on_off_equal("nested_spread_order.ts", src);
    }

    #[test]
    fn packed_struct_dual_object_semantics_on_vs_off() {
        // Exhaustive check of JS semantic boundaries where `PackedStruct` must behave
        // identically to an ordinary `Object` (zero identity split, zero skipped hooks).
        let src = r#"
            interface Point { x: number; y: number; }
            interface Thenable { then: any; val: number; }
            interface IterRes { value: number; done: boolean; }
            interface MyIter { next: any; i: number; }
            interface Desc { value: number; writable: boolean; enumerable: boolean; configurable: boolean; }
            interface Pair { 0: string; 1: number; length: number; }
            interface ErrOpts { cause: string; }
            interface Handler { get: any; getPrototypeOf: any; }

            function mkPoint(x: number, y: number): Point {
                return { x, y };
            }

            // 1. Sloppy `this` identity
            function sloppyThis() { return this; }
            const p1 = mkPoint(3, 4);
            const sloppyEq = sloppyThis.call(p1) === p1;

            // 2. Prototype setter `this` identity
            let setterThis: any = null;
            Object.defineProperty(Object.prototype, "__packed_test_setter", {
                set(v: any) { setterThis = this; },
                configurable: true,
            });
            const p2 = mkPoint(5, 6);
            (p2 as any).__packed_test_setter = 123;
            const setterEq = setterThis === p2;
            delete (Object.prototype as any).__packed_test_setter;

            // 3. Reflect.get / Reflect.set / Reflect.setPrototypeOf
            const p3 = mkPoint(7, 8);
            const rGet = Reflect.get(p3, "x");
            Reflect.set(p3, "x", 70);
            const rSet = p3.x;
            const childObj = {};
            const rProtoOk = Reflect.setPrototypeOf(childObj, p3);
            const rProtoEq = Object.getPrototypeOf(childObj) === p3;

            // 4. Proxy with PackedStruct target & handler (including getPrototypeOf trap)
            const pTarget = mkPoint(10, 20);
            const pProto = mkPoint(99, 100);
            let handlerThisEq = false;
            let trapTargetEq = false;
            const handler: Handler = {
                get(target: any, prop: any, recv: any) {
                    handlerThisEq = this === handler;
                    trapTargetEq = target === pTarget;
                    return Reflect.get(target, prop, target);
                },
                getPrototypeOf(target: any) {
                    return pProto;
                },
            };
            const prox = new Proxy(pTarget, handler);
            const proxX = prox.x;
            const proxProtoEq = Object.getPrototypeOf(prox) === pProto;
            const forInKeys: string[] = [];
            for (const k in prox) forInKeys.push(k);

            // 5. Constructors (base & derived) returning PackedStruct
            const pCtor = mkPoint(1, 2);
            function BaseCtor() { return pCtor; }
            const baseEq = new (BaseCtor as any)() === pCtor;
            class BaseClass {}
            class DerivedClass extends BaseClass {
                constructor() {
                    super();
                    return pCtor as any;
                }
            }
            const derivedEq = new DerivedClass() === pCtor;

            // 6. Object.defineProperty descriptor as PackedStruct
            const desc: Desc = { value: 321, writable: true, enumerable: true, configurable: true };
            const defObj: any = {};
            Object.defineProperty(defObj, "k", desc);

            // 7. ToPrimitive (`this` identity + returning PackedStruct throws TypeError)
            const pPrim: any = mkPoint(11, 22);
            let primThisEq = false;
            pPrim.valueOf = function() { primThisEq = this === pPrim; return 77; };
            const primVal = +pPrim;
            const pBadPrim: any = mkPoint(1, 1);
            pBadPrim.valueOf = () => mkPoint(2, 2);
            pBadPrim.toString = () => mkPoint(3, 3);
            let badPrimThrew = false;
            try { +pBadPrim; } catch (e) { badPrimThrew = e instanceof TypeError; }

            // 8. Error cause options, Object.fromEntries, new Map
            const errOpts: ErrOpts = { cause: "boom" };
            const errCause = (new Error("fail", errOpts) as any).cause;
            const pair1: Pair = { 0: "k1", 1: 42, length: 2 };
            const fromEnt = Object.fromEntries([pair1 as any]).k1;
            const mapVal = new Map([pair1 as any]).get("k1");

            // 9. Iterator returning PackedStruct IteratorResult & PackedStruct iterable
            function mkIter(): MyIter {
                return {
                    i: 0,
                    next(): IterRes {
                        const idx = this.i++;
                        return { value: idx * 10, done: idx >= 3 };
                    },
                };
            }
            const iterable = { [Symbol.iterator]() { return mkIter(); } };
            const spreadIter = [...iterable];

            function* genWrap() { return yield* iterable; }
            const genVals = [...genWrap()];
            const helperVals = Iterator.from(mkIter()).map((v: number) => v + 1).toArray();

            // 10. Async/await thenable PackedStruct & Promise.prototype.finally
            let asyncRes = "pending";
            let finallyCalled = false;
            const thenable: Thenable = {
                val: 555,
                then(resolve: any) {
                    resolve(this === thenable ? this.val : -1);
                },
            };
            Promise.prototype.finally.call(thenable, () => { finallyCalled = true; });
            (async () => {
                const v = await thenable;
                const p4 = mkPoint(8, 9);
                const awaitedPlain = await p4;
                asyncRes = v + ":" + (awaitedPlain === p4) + ":" + finallyCalled;
            })();

            globalThis.__result = () => JSON.stringify({
                sloppyEq,
                setterEq,
                rGet,
                rSet,
                rProtoOk,
                rProtoEq,
                handlerThisEq,
                trapTargetEq,
                proxX,
                proxProtoEq,
                forInKeys,
                baseEq,
                derivedEq,
                defK: defObj.k,
                primThisEq,
                primVal,
                badPrimThrew,
                errCause,
                fromEnt,
                mapVal,
                spreadIter,
                genVals,
                helperVals,
                asyncRes,
            });
            "scheduled"
        "#;

        // Run with jobs drained so asyncRes is resolved, then read `__result()`.
        let run_full = |perceus: bool| -> String {
            let runtime = Runtime::new();
            let context = runtime.context();
            let opts = EvalOptions::new("dual_obj.ts").with_perceus(perceus);
            context.eval_with_options(src, &opts).unwrap();
            runtime.run_jobs().unwrap();
            let val = context.eval("__result()").unwrap();
            super::text(&val)
        };

        let on = run_full(true);
        let off = run_full(false);
        assert_eq!(on, off, "ON vs OFF drift:\n  ON:  {on}\n  OFF: {off}");
        assert!(on.contains("\"sloppyEq\":true"), "{on}");
        assert!(on.contains("\"setterEq\":true"), "{on}");
        assert!(on.contains("\"rProtoEq\":true"), "{on}");
        assert!(on.contains("\"handlerThisEq\":true"), "{on}");
        assert!(on.contains("\"trapTargetEq\":true"), "{on}");
        assert!(on.contains("\"proxProtoEq\":true"), "{on}");
        assert!(on.contains("\"baseEq\":true"), "{on}");
        assert!(on.contains("\"derivedEq\":true"), "{on}");
        assert!(on.contains("\"defK\":321"), "{on}");
        assert!(on.contains("\"primThisEq\":true"), "{on}");
        assert!(on.contains("\"badPrimThrew\":true"), "{on}");
        assert!(on.contains("\"errCause\":\"boom\""), "{on}");
        assert!(on.contains("\"fromEnt\":42"), "{on}");
        assert!(on.contains("\"mapVal\":42"), "{on}");
        assert!(on.contains("\"spreadIter\":[0,10,20]"), "{on}");
        assert!(on.contains("\"genVals\":[0,10,20]"), "{on}");
        assert!(on.contains("\"helperVals\":[1,11,21]"), "{on}");
        assert!(on.contains("\"asyncRes\":\"555:true:true\""), "{on}");
    }

    #[test]
    fn perceus_corpus_differential_on_vs_off() {
        // Run the entire Perceus corpus script with Perceus ON vs OFF and verify
        // byte-for-byte identical output.
        let corpus = include_str!("../core/tests/corpus/perceus.js");
        let run_capture = |perceus: bool| -> String {
            let runtime = Runtime::new();
            let context = runtime.context();
            let wrapped = format!(
                "const __out = []; function print(...a) {{ __out.push(a.join(' ')); }}\n{corpus}\n__out.join('\\n')"
            );
            let opts = EvalOptions::new("perceus_corpus.js").with_perceus(perceus);
            let val = context.eval_with_options(&wrapped, &opts).unwrap();
            runtime.print_value(&val).unwrap()
        };
        let on = run_capture(true);
        let off = run_capture(false);
        assert_eq!(on, off, "Perceus corpus ON vs OFF mismatch");
        assert!(on.len() > 20, "expected non-empty corpus output");
    }

    #[test]
    fn perceus_parked_registers_and_sroa_survive_calls() {
        let runtime = Runtime::new();
        let context = runtime.context();
        let js_source = br#"
            function helper(a, b) {
                let t1 = a + 1;
                let t2 = b + 2;
                let t3 = Math.fround(t1 + t2);
                return t3;
            }
            function tweenTo(t, target, duration) {
                return {
                    value: t.value,
                    from: t.value,
                    to: target,
                    elapsed: helper(0, 1),
                    duration: Math.fround(duration),
                };
            }
            function spreadWithCall(s, delta) {
                return {
                    ...s,
                    a: s.a + 1,
                    b: helper(delta, 2),
                    c: s.c + delta,
                };
            }
            function sroaAcrossCall(x, y) {
                const box = { x: x + 1, y: y + 2, z: x + y };
                const k = helper(x, y);
                return box.x + box.y + box.z + k;
            }
            let tw = { value: 0.25, from: 0, to: 1, elapsed: 0, duration: 1 };
            for (let i = 0; i < 50; i = i + 1) {
                tw = tweenTo(tw, i * 0.5, 2.5);
            }
            let sp = { a: 1, b: 2, c: 3, d: 4 };
            for (let i = 0; i < 20; i = i + 1) {
                sp = spreadWithCall(sp, i);
            }
            const sr = sroaAcrossCall(10, 20);
            `${tw.value}|${tw.from}|${tw.to}|${tw.elapsed}|${tw.duration}|${sp.a}|${sp.b}|${sp.c}|${sp.d}|${sr}`
        "#;

        let disasm = runtime
            .disassemble(js_source, "park_call.js")
            .expect("disassemble park_call.js");
        assert!(
            disasm.contains("ReuseObjectLit") && disasm.contains("ReuseSpreadLit"),
            "expected ReuseObjectLit and ReuseSpreadLit:\n{disasm}"
        );
        let result = context
            .eval_bytes_with_filename(js_source, "park_call.js")
            .expect("run park_call.js");
        let Value::String(s) = result else {
            panic!("expected string, got {result:?}");
        };
        assert_eq!(s.to_utf8_lossy(), "0.25|0.25|24.5|4|2.5|21|24|193|4|96");

        // Also test TypeScript NewPackedStruct with a call inside a later field initializer.
        let ts_source = br#"
            interface Point3 {
                x: number;
                y: number;
                z: number;
            }
            function bump(v: number): number {
                let a = v + 1;
                let b = a * 2;
                return Math.fround(b);
            }
            function makePoint(x: number, y: number): Point3 {
                return { x: x + 10, y: y + 20, z: bump(x + y) };
            }
            function run(): string {
                let acc = 0;
                for (let i = 0; i < 100; i = i + 1) {
                    const p: Point3 = makePoint(i, i + 1);
                    acc = acc + p.x + p.y + p.z;
                }
                return `${acc}`;
            }
            run()
        "#;
        let ts_res = context
            .eval_bytes_with_filename(ts_source, "park_packed.ts")
            .expect("run park_packed.ts");
        let Value::String(ts_s) = ts_res else {
            panic!("expected string, got {ts_res:?}");
        };
        // Per iteration: (i+10) + (i+21) + 2*(2i+2) = 6i + 35. Sum over i=0..99: 6*4950 + 3500 = 33200.
        assert_eq!(ts_s.to_utf8_lossy(), "33200");

        // Zero-arg, zero-local arrow/getter functions also lower matching literals to NewPackedStruct
        // and only serialize referenced schemas into each CodeUnit.
        let zero_local_ts = br#"
            interface UnusedA { u1: number; u2: number; }
            interface UnusedB { v1: string; v2: boolean; }
            interface StyleBox { insetT: number; opacity: number; }
            const makeStyle = () => ({ insetT: 12, opacity: 0.75 });
            const st = makeStyle();
            st.insetT + st.opacity * 100
        "#;
        let zl_disasm = runtime
            .disassemble(zero_local_ts, "zero_local_packed.ts")
            .expect("disassemble zero_local_packed.ts");
        assert!(
            zl_disasm.contains("NewPackedStruct"),
            "expected NewPackedStruct in zero-local arrow function:\n{zl_disasm}"
        );
        let zl_res = context
            .eval_bytes_with_filename(zero_local_ts, "zero_local_packed.ts")
            .expect("run zero_local_packed.ts");
        assert_eq!(zl_res, Value::Float(87.0));
    }

    #[test]
    fn perceus_packed_struct_ic_and_branching_field_literals() {
        let runtime = Runtime::new();
        let branch_ts = br#"
            interface SignalState {
                value: any;
                observers: any;
                observerSlots: any;
                comparator: any;
            }
            interface WindowView {
                visible: boolean;
                open: boolean;
                left: number;
                top: number;
                width: number;
                height: number;
                opacity: number;
            }
            function createSignal(val: any, options?: any): SignalState {
                return {
                    value: val,
                    observers: null,
                    observerSlots: null,
                    comparator: options ? options.equals || false : false,
                };
            }
            function makeWindowView(state: number, x: number, y: number): WindowView {
                return {
                    visible: state !== 0,
                    open: state === 1 || state === 2,
                    left: x >= 0 ? x : 0,
                    top: y >= 0 ? y : 0,
                    width: state === 2 ? 320 : 160,
                    height: (state && 240) || 120,
                    opacity: state ? 1.0 : 0.0,
                };
            }
        "#;
        let disasm = runtime
            .disassemble(branch_ts, "branch_packed.ts")
            .expect("disassemble branch_packed.ts");
        let packed_count = disasm.matches("NewPackedStruct").count();
        assert!(
            packed_count >= 2,
            "expected NewPackedStruct in both createSignal and makeWindowView, got {packed_count}:\n{disasm}"
        );

        let diff_ts = r#"
            interface SignalState {
                value: any;
                observers: any;
                observerSlots: any;
                comparator: any;
            }
            interface ComputationNode {
                fn: any;
                state: number;
                sources: any;
                value: any;
                owner: any;
                context: any;
                pure: boolean;
            }
            interface WindowView {
                visible: boolean;
                open: boolean;
                left: number;
                top: number;
                width: number;
                height: number;
                opacity: number;
            }
            interface Pair2 {
                x: number;
                y: number;
            }
            interface OuterPair {
                tag: number;
                pair: Pair2;
            }

            function createSignal(value: any, options?: any): SignalState {
                const s: SignalState = {
                    value,
                    observers: null,
                    observerSlots: null,
                    comparator: options ? options.equals || undefined : undefined,
                };
                return s;
            }

            function createComp(fn: any, init: any, owner: any, pure: boolean): ComputationNode {
                return {
                    fn,
                    state: pure ? 1 : 2,
                    sources: null,
                    value: init ?? 0,
                    owner,
                    context: owner ? owner.context : null,
                    pure: !!pure,
                };
            }

            function makeView(st: number, x: number, y: number): WindowView {
                return {
                    visible: st !== 0,
                    open: st === 1 || st === 2,
                    left: x > 0 ? x : 0,
                    top: y > 0 ? y : 0,
                    width: st === 2 ? 640 : 320,
                    height: st === 2 ? 360 : 180,
                    opacity: st === 0 ? 0 : 0.875,
                };
            }

            function makeOuter(flag: boolean, a: number): OuterPair {
                return {
                    tag: flag ? 1 : 2,
                    pair: flag ? { x: a, y: a + 1 } : { x: a * 2, y: a * 3 },
                };
            }

            // Unannotated JS helpers exercise GetField / SetField ICs (mono, poly, mega)
            // and short captured/argument CallPlan closures on PackedStruct receivers.
            function readSignalUnannotated(s) {
                return s.value;
            }
            function writeSignalUnannotated(s, next) {
                s.value = next;
            }
            function readViewSumUnannotated(v) {
                return (v.visible ? 1000 : 0) + (v.open ? 100 : 0) + v.left + v.top + v.width + v.height + v.opacity * 8;
            }
            function toggleViewUnannotated(v, flag, nx) {
                v.open = flag;
                v.left = nx;
            }
            const typedLeft = (v: WindowView) => v.left;

            const wm = new WeakMap();
            const sigA = createSignal(10);
            const sigB = createSignal(20, { equals: (a, b) => a === b });
            wm.set(sigA, "alpha");
            wm.set(sigB, "beta");

            // Captured CallPlan thunks (`() => captured` and `() => captured.field` and `() => typedPacked.field`)
            const readA = () => sigA.value;
            const getSigRef = () => sigA;
            const view0 = makeView(2, 15, 25);
            const readViewLeftThunk = () => view0.left;

            let total = 0;
            for (let i = 0; i < 40; i++) {
                writeSignalUnannotated(sigA, readSignalUnannotated(sigA) + 1);
                writeSignalUnannotated(sigB, readSignalUnannotated(sigB) + (i & 1));
                total += readA() + readSignalUnannotated(getSigRef());
            }

            // Cold-inflate `viewInflated` via extra property & type-changing write while
            // keeping `viewClean` uninflated in the same `WindowView` slab!
            const viewInflated = makeView(1, 5, 6);
            const viewClean = makeView(2, 30, 40);
            const refBefore = viewInflated;
            toggleViewUnannotated(viewClean, false, 33);
            toggleViewUnannotated(viewInflated, true, 77);
            (viewInflated as any).extraTag = 999;
            (viewInflated as any).left = "not-a-number";
            const idPreserved = refBefore === viewInflated;

            // Polymorphic GetField/SetField mixing PackedStruct + inflated PackedStruct + plain Object
            const plainView = { visible: true, open: true, left: 12, top: 8, width: 100, height: 50, opacity: 0.5 };
            let polyAcc = "";
            for (const item of [viewClean, plainView, viewInflated, view0]) {
                polyAcc += String(item.left) + ":" + String(item.open) + ",";
            }

            // Inherited prototype property IC on PackedStruct + invalidation via getter
            (Object.prototype as any).__packedProtoVal = 7;
            const readProto = (o) => o.__packedProtoVal;
            const p1 = readProto(viewClean) + readProto(viewClean);
            Object.defineProperty(Object.prototype, "__packedProtoVal", {
                get() { return this === viewClean ? 42 : 9; },
                configurable: true,
            });
            const p2 = readProto(viewClean) + readProto(plainView);
            delete (Object.prototype as any).__packedProtoVal;

            // Megamorphic GetField (>5 distinct shapes/schemas + PackedStruct)
            const megaRead = (o) => o.value;
            const megaItems = [
                sigA,
                createComp(() => 1, 55, { context: "ctx" }, true),
                { a: 1, value: 3 },
                { a: 1, b: 2, value: 4 },
                { a: 1, b: 2, c: 3, value: 5 },
                { a: 1, b: 2, c: 3, d: 4, value: 6 },
                { x: 9, value: 7 },
            ];
            let megaSum = 0;
            for (let r = 0; r < 4; r++) {
                for (const m of megaItems) {
                    megaSum += megaRead(m);
                }
            }

            // Exception inside conditional field initializer inside try/catch
            let caughtMsg = "";
            function boom(): number { throw new Error("field-boom"); }
            try {
                const bad = makeOuter(true, 3);
                const worse: OuterPair = {
                    tag: bad.tag + 1,
                    pair: bad.tag > 0 ? { x: boom(), y: 1 } : { x: 2, y: 3 },
                };
                total += worse.tag;
            } catch (e: any) {
                caughtMsg = e.message;
            }

            // Proxy wrapping a PackedStruct
            const prox = new Proxy(sigA, {
                get(t, k, r) { return Reflect.get(t, k, r); },
            });

            const out1 = makeOuter(true, 10);
            const out2 = makeOuter(false, 10);

            JSON.stringify({
                total,
                sigA: sigA.value,
                sigB: sigB.value,
                hasComp: typeof sigB.comparator === "function",
                wm: wm.get(sigA) + ":" + wm.get(sigB),
                view0Left: typedLeft(view0) + readViewLeftThunk(),
                cleanSum: readViewSumUnannotated(viewClean),
                idPreserved,
                polyAcc,
                proto: [p1, p2],
                megaSum,
                caughtMsg,
                proxVal: prox.value,
                outers: [out1.tag, out1.pair.x, out1.pair.y, out2.tag, out2.pair.x, out2.pair.y],
            })
        "#;
        let out = assert_perceus_on_off_equal("packed_ic_branch.ts", diff_ts);
        assert!(out.contains("\\\"idPreserved\\\":true"), "{out}");
        assert!(
            out.contains("\\\"caughtMsg\\\":\\\"field-boom\\\""),
            "{out}"
        );
        assert!(out.contains("\\\"proto\\\":[14,51]"), "{out}");
        assert!(out.contains("\\\"outers\\\":[1,10,11,2,20,30]"), "{out}");
    }

    #[test]
    fn perceus_array_with_wide_packed_struct_ternary_aliases_and_multi_borrow_on_vs_off() {
        // Differential test (perceus=true vs perceus=false) covering:
        // 1. >16-field (24-field) `PackedStruct` + >8-override (12-override) nested spreads
        // 2. `windows: WinBox[]` for-loop `.with(i, ...)` in-place updates (inline spread + helper call)
        // 3. Ternary expressions inside object literals and spread overrides
        // 4. Local read-only field aliases (`const hud = s.hud; const wins = s.windows;`)
        // 5. Multi-child nested updates in a single outer spread (`hud: { ...hud, ... }, windows: wins.with(...)`)
        // 6. Multi-parameter `TREE_BORROW` views `(s: AppState, ctx: number, theme: ThemeBox)`
        // 7. Negative indices, RangeError unwinding, shared array COW, and monkey-patched `Array.prototype.with`!
        let src = r#"
            interface WinBox {
                id: number;
                x: number;
                y: number;
                w: number;
                h: number;
                open: boolean;
                alpha: number;
            }
            interface Hud24 {
                f0: number; f1: number; f2: number; f3: number;
                f4: number; f5: number; f6: number; f7: number;
                f8: number; f9: number; f10: number; f11: number;
                f12: number; f13: number; f14: number; f15: number;
                f16: number; f17: number; f18: number; f19: number;
                f20: boolean; f21: boolean; f22: boolean; f23: boolean;
            }
            interface ThemeBox {
                scale: number;
                dark: boolean;
            }
            interface AppState {
                frame: number;
                activeWin: number;
                hud: Hud24;
                windows: WinBox[];
            }

            function stepOneWin(w: WinBox, dt: number): WinBox {
                return {
                    ...w,
                    x: w.open ? w.x + dt : w.x - 1,
                    y: w.open ? w.y + 2 : w.y,
                    alpha: w.open ? 100 : 0,
                };
            }

            function stepWindowsLoop(wins: WinBox[], dt: number): WinBox[] {
                let acc = wins;
                for (let i = 0; i < acc.length; i = i + 1) {
                    acc = acc.with(i, stepOneWin(acc[i], dt));
                }
                return acc;
            }

            function stepApp(s: AppState, tick: number): AppState {
                const hud = s.hud;
                const wins = s.windows;
                const targetIdx = tick % wins.length;
                // 12 overrides inside `hud` (> 8) + ternaries + multi-child (`hud` + `windows`)!
                let next: AppState = {
                    ...s,
                    frame: s.frame + 1,
                    activeWin: tick % 2 === 0 ? targetIdx : s.activeWin,
                    hud: {
                        ...hud,
                        f0: hud.f0 + 1,
                        f1: hud.f1 + 2,
                        f2: tick % 2 === 0 ? hud.f2 + 3 : hud.f2,
                        f3: hud.f3 + 4,
                        f4: hud.f4 + 5,
                        f5: hud.f5 + 6,
                        f6: hud.f6 + 7,
                        f7: hud.f7 + 8,
                        f8: hud.f8 + 9,
                        f9: hud.f9 + 10,
                        f18: hud.f18 + 11,
                        f20: !hud.f20,
                    },
                    windows: wins.with(targetIdx, {
                        ...wins[targetIdx],
                        open: !wins[targetIdx].open,
                        w: wins[targetIdx].open ? 320 : 640,
                    }),
                };
                next = {
                    ...next,
                    windows: stepWindowsLoop(next.windows, (tick % 3) + 1),
                };
                return next;
            }

            function renderWinRow(w: WinBox, ctx: number): number {
                return (w.open ? w.x + w.y + w.w : w.alpha) + ctx;
            }

            // Multi-parameter TREE_BORROW view (struct + primitive + struct + loop sub-local)!
            function renderApp(s: AppState, ctx: number, theme: ThemeBox): number {
                let sum = s.frame + s.hud.f0 + s.hud.f9 + s.hud.f18 + (s.hud.f20 ? 10 : 0);
                for (let i = 0; i < s.windows.length; i = i + 1) {
                    const w = s.windows[i];
                    sum = sum + renderWinRow(w, ctx) * theme.scale;
                }
                return sum + (theme.dark ? 7 : 3);
            }

            function initApp(): AppState {
                return {
                    frame: 0,
                    activeWin: 0,
                    hud: {
                        f0: 1, f1: 2, f2: 3, f3: 4, f4: 5, f5: 6, f6: 7, f7: 8,
                        f8: 9, f9: 10, f10: 11, f11: 12, f12: 13, f13: 14, f14: 15, f15: 16,
                        f16: 17, f17: 18, f18: 19, f19: 20,
                        f20: false, f21: true, f22: false, f23: true,
                    },
                    windows: [
                        { id: 0, x: 10, y: 20, w: 300, h: 200, open: true, alpha: 100 },
                        { id: 1, x: 30, y: 40, w: 300, h: 200, open: false, alpha: 0 },
                        { id: 2, x: 50, y: 60, w: 300, h: 200, open: true, alpha: 100 },
                        { id: 3, x: 70, y: 80, w: 300, h: 200, open: false, alpha: 0 },
                    ],
                };
            }

            function testEdgeCases(): string {
                // Shared array COW + negative index + RangeError
                let shared = [{ id: 0, x: 1, y: 2, w: 3, h: 4, open: true, alpha: 10 },
                              { id: 1, x: 5, y: 6, w: 7, h: 8, open: false, alpha: 0 }];
                const keep = shared;
                shared = shared.with(-1, { ...shared[1], x: 99 });
                let rangeThrew = false;
                try {
                    shared = shared.with(5, { ...shared[0], x: 123 });
                } catch (e: any) {
                    rangeThrew = e instanceof RangeError;
                }
                // Monkey-patched `Array.prototype.with` must observe unmodified receiver!
                const origWith = Array.prototype.with;
                let observedFirstX = -1;
                (Array.prototype as any).with = function(idx: number, val: any) {
                    observedFirstX = this[idx].x;
                    return origWith.call(this, idx, val);
                };
                function updatePatched(arr: WinBox[]): WinBox[] {
                    return arr.with(0, { ...arr[0], x: 777 });
                }
                let pArr: WinBox[] = [{ id: 0, x: 42, y: 1, w: 1, h: 1, open: true, alpha: 1 }];
                pArr = updatePatched(pArr);
                Array.prototype.with = origWith;
                return `${keep[1].x}|${shared[1].x}|${rangeThrew}|${observedFirstX}|${pArr[0].x}`;
            }

            function main(): string {
                let s: AppState = initApp();
                const theme: ThemeBox = { scale: 2, dark: true };
                let viewAcc = 0;
                for (let t = 0; t < 40; t = t + 1) {
                    s = stepApp(s, t);
                    viewAcc = viewAcc + renderApp(s, t, theme);
                }
                return `${s.frame}|${s.activeWin}|${s.hud.f0}|${s.hud.f9}|${s.hud.f18}|${s.hud.f20}|${s.windows[0].x}|${s.windows[3].w}|${viewAcc}|${testEdgeCases()}`;
            }
            main()
        "#;
        assert_perceus_on_off_equal("wide_array_with_perceus.ts", src);

        let rt = Runtime::new();
        let disasm = rt
            .disassemble(src.as_bytes(), "wide_array_with_perceus.ts")
            .unwrap();
        assert!(
            disasm.contains("TakeUniqueElem") && disasm.contains("ReuseArrayWith"),
            "expected TakeUniqueElem and ReuseArrayWith in disassembly:\n{disasm}"
        );
    }

    #[test]
    fn linear_state_cross_frame_api_es_module_perceus_and_diagnostics() {
        use quickjs_oxide::CompileOptions;

        let runtime = Runtime::new();
        let context = runtime.context();

        // 1. Cross-frame `set_linear_state_cloned` + `step_linear` + `borrow_linear`
        //    over an ES Module exporting `initState`, `step`, and `render`!
        let mod_src = br#"
            export interface ItemBox {
                id: number;
                val: number;
            }
            export interface CounterState {
                ticks: number;
                items: ItemBox[];
            }
            function bumpItem(it: ItemBox, delta: number): ItemBox {
                return { ...it, val: it.val + delta };
            }
            export function initState(): CounterState {
                return {
                    ticks: 0,
                    items: [
                        { id: 0, val: 10 },
                        { id: 1, val: 20 },
                        { id: 2, val: 30 },
                    ],
                };
            }
            export function step(s: CounterState, delta: number): CounterState {
                const idx = s.ticks % s.items.length;
                const items = s.items;
                return {
                    ...s,
                    ticks: s.ticks + 1,
                    items: items.with(idx, bumpItem(items[idx], delta)),
                };
            }
            export function render(s: CounterState, bonus: number): number {
                let total = s.ticks + bonus;
                for (let i = 0; i < s.items.length; i = i + 1) {
                    const it = s.items[i];
                    total = total + it.val;
                }
                return total;
            }
        "#;
        let mod_opts = CompileOptions::new("linear_app.mts").perceus_report();
        let compiled_mod = context
            .compile_module_bytes_with_options(mod_src, &mod_opts)
            .expect("compile linear_app.mts");
        let _ = context
            .execute_module(&compiled_mod)
            .expect("execute linear_app.mts");
        let report_lines = runtime.take_perceus_diagnostics().unwrap();
        assert!(
            report_lines
                .iter()
                .any(|l| l.contains("fn step") && l.contains("unique=true(tree=true)")),
            "expected step to report unique=true(tree=true): {report_lines:?}"
        );
        assert!(
            report_lines
                .iter()
                .any(|l| l.contains("fn render") && l.contains("borrow=0x01(tree=true)")),
            "expected render to report borrow=0x01(tree=true): {report_lines:?}"
        );

        let setup_mod = context
            .compile_module_with_filename(
                "import { initState, step, render } from 'linear_app.mts';\n\
                 globalThis.__init = initState();\n\
                 globalThis.__step = step;\n\
                 globalThis.__render = render;",
                "boot.mts",
            )
            .unwrap();
        let _ = context.execute_module(&setup_mod).unwrap();

        let global = context.global_object().unwrap();
        let init_val = context.get_property(&global, "__init").unwrap();
        let step_obj: quickjs_oxide::ObjectRef = context.get(&global, "__step").unwrap();
        let render_obj: quickjs_oxide::ObjectRef = context.get(&global, "__render").unwrap();
        let step_fn = runtime.as_callable(&step_obj).unwrap().unwrap();
        let render_fn = runtime.as_callable(&render_obj).unwrap().unwrap();

        assert!(!context.has_linear_state().unwrap());
        context.set_linear_state_cloned(&init_val).unwrap();
        assert!(context.has_linear_state().unwrap());

        let mut total_rendered = 0i32;
        for frame in 0..30i32 {
            context.step_linear(&step_fn, (frame % 5 + 1,)).unwrap();
            let v: i32 = context.borrow_linear(&render_fn, (100,)).unwrap();
            total_rendered += v;
        }
        let final_view: i32 = context.borrow_linear(&render_fn, (0,)).unwrap();
        // Initial sum of items = 60. Sum of (frame % 5 + 1) over 0..29 = 6 * (1+2+3+4+5) = 90.
        // Final ticks = 30. So final_view = 30 + 60 + 90 = 180.
        assert_eq!(final_view, 180);
        assert!(total_rendered > 4000);
        context.clear_linear_state().unwrap();
        assert!(!context.has_linear_state().unwrap());

        // 2. Verify `--perceus-warn` reports oversized >64-field interfaces and escaped struct params!
        let mut fields_66 = String::new();
        for i in 0..66 {
            fields_66.push_str(&format!("k{i}: number; "));
        }
        let warn_src = format!(
            "interface TooWide {{ {fields_66} }}\n\
             interface Box2 {{ a: number; b: number; }}\n\
             let leaked: any = null;\n\
             function badStep(s: Box2): Box2 {{\n\
                 leaked = s;\n\
                 return {{ ...s, a: s.a + 1 }};\n\
             }}"
        );
        let warn_opts = CompileOptions::new("warn_test.ts").perceus_warn();
        let _ = context
            .compile_with_options(&warn_src, &warn_opts)
            .expect("compile warn_test.ts");
        let warns = runtime.take_perceus_diagnostics().unwrap();
        assert!(
            warns
                .iter()
                .any(|w| w.contains("TooWide") && w.contains("66 fields")),
            "expected >64-field warning in {warns:?}"
        );
        assert!(
            warns
                .iter()
                .any(|w| w.contains("[badStep]") && w.contains("struct parameter 's'")),
            "expected escaped struct parameter warning in {warns:?}"
        );
    }

    #[test]
    fn perceus_ui_v1_tree_reads_non_retaining_host_and_eager_string_free() {
        use quickjs_oxide::engine::api::core::{DeclaredOwnership, PerceusIssueKind};
        use quickjs_oxide::{EvalOptions, FunctionOptions, GcPolicy, Value};
        use std::cell::RefCell;
        use std::rc::Rc;

        let runtime = Runtime::new();
        runtime.set_gc_policy(GcPolicy::Manual).unwrap();
        runtime.set_collect_perceus_reports(true).unwrap();
        let context = runtime.context();
        let global = context.global_object().unwrap();

        let last_rendered: Rc<RefCell<(i32, String)>> = Rc::new(RefCell::new((0, String::new())));
        let sink_ref = Rc::clone(&last_rendered);
        let ui_text = context
            .new_function(
                FunctionOptions::new("uiText").length(2).non_retaining(true),
                move |scope: &mut quickjs_oxide::Scope<'_>| {
                    let id = match scope.arg(0) {
                        Value::Int(n) => n,
                        Value::Float(f) => f as i32,
                        _ => -1,
                    };
                    let text = scope
                        .arg(1)
                        .as_js_string()
                        .map(|s| s.to_utf8_lossy())
                        .unwrap_or_default();
                    *sink_ref.borrow_mut() = (id, text);
                    Ok(Value::Undefined)
                },
            )
            .unwrap();
        context.set(&global, "uiText", &ui_text).unwrap();

        // Layers 3.1 (inspect-only), 3.3 (navigation chains through nullable/array children),
        // and 3.4 + E3 (borrowed strings & template/concat strings passed to non-retaining host fn)!
        let app_src = r#"
            interface UserProfile {
                name: string;
                role: string;
            }
            interface RowItem {
                id: number;
                title: string;
            }
            interface UiState {
                status: string;
                count: number;
                label: string;
                user: UserProfile | null;
                rows: RowItem[];
            }

            function initApp(): UiState {
                return {
                    status: "ready",
                    count: 0,
                    label: "initial-dynamic-label-payload-exceeding-22-bytes",
                    user: { name: "Ada Lovelace", role: "architect" },
                    rows: [
                        { id: 1, title: "first-row-long-heap-string-payload" },
                        { id: 2, title: "second-row-long-heap-string-payload" },
                    ],
                };
            }

            function stepApp(s: UiState, stepNo: number): UiState {
                const nextCount = s.count + 1;
                return {
                    ...s,
                    count: nextCount,
                    label: `frame-${stepNo}-dynamic-string-payload-exceeding-22-bytes-${nextCount}`,
                };
            }

            function inspectUser(u: UserProfile): number {
                return u.name.length;
            }

            function renderApp(s: UiState): number {
                // Layer 3.1: inspect-only reads (`===`, `!==`, `typeof`, `!`, truthy branch)
                if (s.status !== "ready" || !s.label || typeof s.label !== "string") {
                    return -1;
                }
                // Layer 3.4: direct borrowed string field + template concat + `+` concat -> non-retaining `uiText`
                uiText(1, s.label);
                uiText(2, '[' + s.label + ']');
                uiText(3, `Count: ${s.count} (${s.label})`);
                // Layer 3.3: navigation through nullable struct & array of structs + borrowing sibling helper
                if (s.user !== null) {
                    const u = s.user;
                    if (u.role === "architect" && inspectUser(s.user) > 0) {
                        uiText(4, `User: ${u.name} / ${s.user?.role}`);
                    }
                }
                let seen = 0;
                for (let i = 0; i < s.rows.length; i = i + 1) {
                    if (s.rows[i].title !== "") {
                        uiText(10 + i, s.rows[i].title);
                        seen = seen + s.rows[i].id;
                    }
                }
                return s.count + seen;
            }

            let retainedGlobal: unknown = null;
            function retainSink(x: unknown): number {
                retainedGlobal = x;
                return 1;
            }

            // Layer 3.2: escaping a non-primitive subtree as a general value keeps `tree=true`
            // via `EscapeReg`, while emitting `PerceusIssueKind::SubtreeEscape` for `PUI801`!
            function renderEscapingSubtree(s: UiState): number {
                if (s.user !== null) {
                    return retainSink(s.user);
                }
                return 0;
            }
        "#;

        let eval_opts = EvalOptions::new("ui_tree_reads.ts")
            .typescript()
            .declare_ownership("stepApp", DeclaredOwnership::TreeUniqueInOut)
            .declare_ownership("renderApp", DeclaredOwnership::TreeBorrow)
            .declare_ownership("renderEscapingSubtree", DeclaredOwnership::TreeBorrow);
        context.eval_with_options(app_src, &eval_opts).unwrap();

        let reports = runtime.take_perceus_reports().unwrap();
        let step_rep = reports
            .iter()
            .find(|r| r.function_name == "stepApp")
            .expect("stepApp report");
        assert!(
            step_rep.granted_unique && step_rep.granted_tree_unique && step_rep.declared_granted(),
            "stepApp should satisfy TreeUniqueInOut: {step_rep:?}"
        );
        let render_rep = reports
            .iter()
            .find(|r| r.function_name == "renderApp")
            .expect("renderApp report");
        assert!(
            (render_rep.borrow_args & 1) != 0
                && render_rep.granted_tree_borrow
                && render_rep.escaped_reads == 0
                && render_rep.issues.is_empty(),
            "renderApp should have zero EscapeReg and zero issues: {render_rep:?}"
        );
        let esc_rep = reports
            .iter()
            .find(|r| r.function_name == "renderEscapingSubtree")
            .expect("renderEscapingSubtree report");
        assert!(
            (esc_rep.borrow_args & 1) != 0
                && esc_rep.granted_tree_borrow
                && esc_rep.escaped_reads >= 1,
            "Layer 3.2 must preserve tree=true via EscapeReg: {esc_rep:?}"
        );
        assert!(
            esc_rep
                .issues
                .iter()
                .any(|iss| iss.kind == PerceusIssueKind::SubtreeEscape && iss.span.line > 0),
            "Layer 3.2 must emit SubtreeEscape with source span for PUI801: {esc_rep:?}"
        );

        let init_val = context.eval("initApp()").unwrap();
        let step_obj: quickjs_oxide::ObjectRef = context.get(&global, "stepApp").unwrap();
        let render_obj: quickjs_oxide::ObjectRef = context.get(&global, "renderApp").unwrap();
        let step_fn = runtime.as_callable(&step_obj).unwrap().unwrap();
        let render_fn = runtime.as_callable(&render_obj).unwrap().unwrap();

        context.set_linear_state_unique(&init_val).unwrap();
        drop(init_val);
        runtime.run_gc().unwrap();

        // Warm 1 cycle so any one-time IC / constant warmup settles, then reset telemetry.
        context.step_linear(&step_fn, (0i32,)).unwrap();
        let first_out: i32 = context.borrow_linear(&render_fn, ()).unwrap();
        assert_eq!(first_out, 4);
        let baseline_strings = runtime.telemetry().unwrap().live_strings;
        runtime.reset_telemetry().unwrap();

        // Run 150 step + render frames WITHOUT GC (`GcPolicy::Manual`)!
        for frame in 1..=150i32 {
            context.step_linear(&step_fn, (frame,)).unwrap();
            let out: i32 = context.borrow_linear(&render_fn, ()).unwrap();
            assert_eq!(out, (frame + 1) + 3);
        }

        let snap = runtime.telemetry().unwrap();
        #[cfg(not(feature = "gc-stress"))]
        assert_eq!(snap.gc_collections, 0, "no GC may run during the loop");
        assert_eq!(
            snap.perceus_saturations, 0,
            "borrowed strings & non-retaining host calls must cause 0 Perceus saturations: {snap:?}"
        );
        assert_eq!(
            snap.saturated_allocs, 0,
            "all temporary & replaced dynamic strings must stay unique (0 saturated allocs): {snap:?}"
        );
        assert_eq!(
            snap.live_strings, baseline_strings,
            "replaced model strings and temporary formatted render strings must be eagerly freed without GC: {snap:?}"
        );
        assert_eq!(
            last_rendered.borrow().1,
            "second-row-long-heap-string-payload"
        );
    }

    #[test]
    fn perceus_ui_v1_shallow_tree_updates_and_declared_ownership_reports() {
        use quickjs_oxide::engine::api::core::{DeclaredOwnership, PerceusIssueKind};
        use quickjs_oxide::engine::api::image::{DebugInfoMode, compile_script_image_with_reports};
        use quickjs_oxide::{EvalOptions, GcPolicy};

        // E14 + E1: Shallow scalar / string / null updates on a struct that owns nested
        // child structs & arrays MUST be planned in `unique=true(tree=true)` so a runtime
        // `RC_UNIQUE_PARENT` root reuses in place with ZERO allocations!
        let src = r#"
            interface ChildItem {
                id: number;
                done: boolean;
            }
            interface OwnerInfo {
                handle: string;
            }
            interface BoardModel {
                nextId: number;
                filter: string;
                owner: OwnerInfo | null;
                items: ChildItem[];
            }

            function initBoard(): BoardModel {
                return {
                    nextId: 1,
                    filter: "all",
                    owner: { handle: "eric" },
                    items: [{ id: 1, done: false }, { id: 2, done: true }],
                };
            }

            function bumpNextId(s: BoardModel): BoardModel {
                return { ...s, nextId: s.nextId + 1 };
            }

            function setFilterDone(s: BoardModel): BoardModel {
                return { ...s, filter: "done" };
            }

            function clearOwner(s: BoardModel): BoardModel {
                return { ...s, owner: null };
            }

            function readBoard(s: BoardModel): number {
                return s.nextId + s.items.length + (s.owner === null ? 0 : 100);
            }

            let escapedGlobal: unknown = null;
            function violatingUpdate(s: BoardModel): BoardModel {
                escapedGlobal = s;
                return { ...s, nextId: s.nextId + 1 };
            }

            function nonLinearUpdate(s: BoardModel): number {
                return s.nextId;
            }
        "#;

        let declared = vec![
            ("bumpNextId".to_string(), DeclaredOwnership::TreeUniqueInOut),
            (
                "setFilterDone".to_string(),
                DeclaredOwnership::TreeUniqueInOut,
            ),
            ("clearOwner".to_string(), DeclaredOwnership::TreeUniqueInOut),
            ("readBoard".to_string(), DeclaredOwnership::TreeBorrow),
            (
                "violatingUpdate".to_string(),
                DeclaredOwnership::TreeUniqueInOut,
            ),
            (
                "nonLinearUpdate".to_string(),
                DeclaredOwnership::TreeUniqueInOut,
            ),
        ];

        let (_img, _diags, img_reports) = compile_script_image_with_reports(
            src.as_bytes(),
            "board_shallow.ts",
            DebugInfoMode::Full,
            true,
            true,
            false,
            &declared,
        )
        .expect("compile_script_image_with_reports");

        for fn_name in ["bumpNextId", "setFilterDone", "clearOwner"] {
            let r = img_reports
                .iter()
                .find(|r| r.function_name == fn_name)
                .unwrap_or_else(|| panic!("missing report for {fn_name}"));
            assert!(
                r.granted_unique && r.granted_tree_unique && r.declared_granted(),
                "E14 shallow tree update `{fn_name}` must receive unique=true, tree=true: {r:?}"
            );
        }
        let bad_rep = img_reports
            .iter()
            .find(|r| r.function_name == "violatingUpdate")
            .expect("violatingUpdate report");
        assert!(
            !bad_rep.declared_granted(),
            "violatingUpdate must fail declared_granted(): {bad_rep:?}"
        );
        assert!(
            bad_rep
                .issues
                .iter()
                .any(|i| { i.kind == PerceusIssueKind::ParameterEscape && i.span.line > 0 }),
            "expected ParameterEscape with source span: {bad_rep:?}"
        );
        let non_lin_rep = img_reports
            .iter()
            .find(|r| r.function_name == "nonLinearUpdate")
            .expect("nonLinearUpdate report");
        assert!(
            !non_lin_rep.granted_unique && !non_lin_rep.declared_granted(),
            "nonLinearUpdate must fail TreeUniqueInOut: {non_lin_rep:?}"
        );
        assert!(
            non_lin_rep.issues.iter().any(|i| {
                i.kind == PerceusIssueKind::DeclaredOwnershipNotGranted && i.span.line > 0
            }),
            "expected DeclaredOwnershipNotGranted with source span: {non_lin_rep:?}"
        );

        let runtime = Runtime::new();
        runtime.set_gc_policy(GcPolicy::Manual).unwrap();
        let context = runtime.context();
        let mut opts = EvalOptions::new("board_shallow.ts").typescript();
        for (name, own) in &declared {
            opts = opts.declare_ownership(name.clone(), *own);
        }
        context.eval_with_options(src, &opts).unwrap();

        let global = context.global_object().unwrap();
        let init_val = context.eval("initBoard()").unwrap();
        let bump_obj: quickjs_oxide::ObjectRef = context.get(&global, "bumpNextId").unwrap();
        let filter_obj: quickjs_oxide::ObjectRef = context.get(&global, "setFilterDone").unwrap();
        let clear_obj: quickjs_oxide::ObjectRef = context.get(&global, "clearOwner").unwrap();
        let read_obj: quickjs_oxide::ObjectRef = context.get(&global, "readBoard").unwrap();
        let bump_fn = runtime.as_callable(&bump_obj).unwrap().unwrap();
        let filter_fn = runtime.as_callable(&filter_obj).unwrap().unwrap();
        let clear_fn = runtime.as_callable(&clear_obj).unwrap().unwrap();
        let read_fn = runtime.as_callable(&read_obj).unwrap().unwrap();

        context.set_linear_state_cloned(&init_val).unwrap();
        drop(init_val);
        runtime.run_gc().unwrap();

        // Warm 1 call, then verify 100 shallow scalar updates allocate ZERO records and ZERO bytes!
        context.step_linear(&bump_fn, ()).unwrap();
        runtime.reset_telemetry().unwrap();
        for _ in 0..100 {
            context.step_linear(&bump_fn, ()).unwrap();
        }
        let snap = runtime.telemetry().unwrap();
        assert_eq!(
            snap.alloc_count, 0,
            "100 E14 shallow tree updates must perform 0 heap allocations: {snap:?}"
        );
        assert_eq!(snap.alloc_bytes, 0);
        assert_eq!(snap.perceus_saturations, 0);

        context.step_linear(&filter_fn, ()).unwrap();
        assert_eq!(context.borrow_linear::<i32, _>(&read_fn, ()).unwrap(), 204);
        // Clearing `s.owner` to `null` eagerly frees the unique `OwnerInfo` child struct!
        let packed_before_clear = runtime.telemetry().unwrap().live_packed_structs;
        context.step_linear(&clear_fn, ()).unwrap();
        let packed_after_clear = runtime.telemetry().unwrap().live_packed_structs;
        assert_eq!(
            packed_after_clear + 1,
            packed_before_clear,
            "setting `owner: null` on a tree-unique model must eagerly free the old OwnerInfo child struct"
        );
        assert_eq!(context.borrow_linear::<i32, _>(&read_fn, ()).unwrap(), 104);
    }

    #[test]
    fn perceus_ui_v1_recoverable_and_atomic_step_linear() {
        use quickjs_oxide::EvalOptions;

        let runtime = Runtime::new();
        let context = runtime.context();
        let src = r#"
            interface Entry {
                id: number;
                tag: string;
            }
            interface DocState {
                version: number;
                title: string;
                entries: Entry[];
            }

            function initDoc(): DocState {
                return {
                    version: 10,
                    title: "clean-initial-document-title-long-string",
                    entries: [
                        { id: 1, tag: "alpha-entry-long-heap-tag" },
                        { id: 2, tag: "beta-entry-long-heap-tag" },
                    ],
                };
            }

            function recoverDoc(reason: string): DocState {
                return {
                    version: 1,
                    title: `recovered:${reason}`,
                    entries: [{ id: 99, tag: "recovered-entry-long-heap-tag" }],
                };
            }

            function stepMutateThenThrow(s: DocState, mode: number): DocState {
                const mutatedEntries = [...s.entries, { id: 3, tag: "corrupt-partial-entry-tag" }];
                if (mode === 1) {
                    throw new Error("boom-after-partial-mutation");
                }
                if (mode === 2) {
                    // Throw a unique child directly out of `s` to stress unwind saturation!
                    throw mutatedEntries[0];
                }
                return {
                    ...s,
                    version: s.version + 1,
                    title: `committed-v${s.version + 1}-document-title`,
                    entries: mutatedEntries,
                };
            }

            function inspectDoc(s: DocState): string {
                return `${s.version}|${s.title}|${s.entries.length}|${s.entries[0].tag}`;
            }
        "#;
        context
            .eval_with_options(src, &EvalOptions::new("atomic_step.ts").typescript())
            .unwrap();

        let global = context.global_object().unwrap();
        let init_val = context.eval("initDoc()").unwrap();
        let step_obj: quickjs_oxide::ObjectRef =
            context.get(&global, "stepMutateThenThrow").unwrap();
        let inspect_obj: quickjs_oxide::ObjectRef = context.get(&global, "inspectDoc").unwrap();
        let step_fn = runtime.as_callable(&step_obj).unwrap().unwrap();
        let inspect_fn = runtime.as_callable(&inspect_obj).unwrap().unwrap();

        context.set_linear_state_unique(&init_val).unwrap();
        assert!(context.has_linear_state().unwrap());

        // 1. Atomic rollback when `step` throws `new Error(...)` mid-mutation:
        let err1 = context
            .step_linear_atomic(&step_fn, (1i32,))
            .expect_err("mode=1 must throw");
        let quickjs_oxide::RuntimeError::Exception(exc1) = err1 else {
            panic!("expected RuntimeError::Exception, got {err1:?}");
        };
        let msg1: String = context
            .get(exc1.as_object().expect("Error object"), "message")
            .unwrap();
        assert_eq!(msg1, "boom-after-partial-mutation");
        assert!(
            context.has_linear_state().unwrap(),
            "step_linear_atomic must preserve linear state root on throw"
        );
        let snap1: String = context.borrow_linear(&inspect_fn, ()).unwrap();
        assert_eq!(
            snap1,
            "10|clean-initial-document-title-long-string|2|alpha-entry-long-heap-tag"
        );

        // 2. Atomic rollback when `step` throws a unique child object (`mutatedEntries[0]`):
        let _err2 = context
            .step_linear_atomic(&step_fn, (2i32,))
            .expect_err("mode=2 must throw");
        assert!(context.has_linear_state().unwrap());
        let snap2: String = context.borrow_linear(&inspect_fn, ()).unwrap();
        assert_eq!(
            snap2,
            "10|clean-initial-document-title-long-string|2|alpha-entry-long-heap-tag"
        );

        // 3. Atomic commit when `step` succeeds (`mode = 0`):
        context.step_linear_atomic(&step_fn, (0i32,)).unwrap();
        let snap3: String = context.borrow_linear(&inspect_fn, ()).unwrap();
        assert_eq!(
            snap3,
            "11|committed-v11-document-title|3|alpha-entry-long-heap-tag"
        );

        // 4. Non-atomic `step_linear` throwing both `Error` and a unique child leaves
        //    `has_linear_state() == false` cleanly with zero broken RC invariants,
        //    ready for `recoverDoc` + `set_linear_state_unique`!
        let _err_non_atomic = context
            .step_linear(&step_fn, (2i32,))
            .expect_err("non-atomic mode=2 must throw");
        assert!(
            !context.has_linear_state().unwrap(),
            "non-atomic step_linear throw must clear linear root cleanly"
        );
        runtime.run_gc().unwrap();

        let recovered = context.eval("recoverDoc('rollback')").unwrap();
        context.set_linear_state_unique(&recovered).unwrap();
        assert!(context.has_linear_state().unwrap());
        context.step_linear(&step_fn, (0i32,)).unwrap();
        let snap_recovered: String = context.borrow_linear(&inspect_fn, ()).unwrap();
        assert_eq!(
            snap_recovered,
            "2|committed-v2-document-title|2|recovered-entry-long-heap-tag"
        );
    }

    #[test]
    fn perceus_ui_v1_linear_array_ops_zero_copy_and_differential_equivalence() {
        use quickjs_oxide::{EvalOptions, GcPolicy};

        // Part A: Zero-copy in-place E4 array operations (`push`, `pop`, `insert`,
        // `removeAt`, `swap`, `truncate`) under manual GC with eager child deallocation!
        let runtime = Runtime::new();
        runtime.set_gc_policy(GcPolicy::Manual).unwrap();
        let context = runtime.context();
        let ts_src = r#"
            interface TaskNode {
                id: number;
                score: number;
            }
            interface QueueModel {
                tasks: TaskNode[];
            }

            function initQueue(): QueueModel {
                return {
                    tasks: [
                        { id: 1, score: 10 },
                        { id: 2, score: 20 },
                    ],
                };
            }

            function pushTask(s: QueueModel, id: number, score: number): QueueModel {
                return { ...s, tasks: [...s.tasks, { id, score }] };
            }

            function popTask(s: QueueModel): QueueModel {
                return { ...s, tasks: s.tasks.slice(0, -1) };
            }

            function insertTask(s: QueueModel, idx: number, id: number, score: number): QueueModel {
                return { ...s, tasks: s.tasks.toSpliced(idx, 0, { id, score }) };
            }

            function removeTaskAt(s: QueueModel, idx: number): QueueModel {
                return { ...s, tasks: s.tasks.toSpliced(idx, 1) };
            }

            function swapTasks(s: QueueModel, i: number, j: number): QueueModel {
                return { ...s, tasks: s.tasks.with(i, s.tasks[j]).with(j, s.tasks[i]) };
            }

            function truncateTasks(s: QueueModel, n: number): QueueModel {
                return { ...s, tasks: s.tasks.slice(0, n) };
            }

            function digestQueue(s: QueueModel): string {
                let out = "";
                for (let i = 0; i < s.tasks.length; i = i + 1) {
                    if (i > 0) out = out + ",";
                    out = out + `${s.tasks[i].id}:${s.tasks[i].score}`;
                }
                return out;
            }
        "#;
        let disasm = runtime
            .disassemble(ts_src.as_bytes(), "queue_e4.ts")
            .unwrap();
        assert!(
            disasm.contains("ReuseArrayOp"),
            "expected E4 patterns to lower to ReuseArrayOp:\n{disasm}"
        );
        context
            .eval_with_options(ts_src, &EvalOptions::new("queue_e4.ts").typescript())
            .unwrap();

        let global = context.global_object().unwrap();
        let get_fn = |name: &str| -> quickjs_oxide::CallableRef {
            let obj: quickjs_oxide::ObjectRef = context.get(&global, name).unwrap();
            runtime.as_callable(&obj).unwrap().unwrap()
        };
        let push_fn = get_fn("pushTask");
        let pop_fn = get_fn("popTask");
        let insert_fn = get_fn("insertTask");
        let remove_fn = get_fn("removeTaskAt");
        let swap_fn = get_fn("swapTasks");
        let trunc_fn = get_fn("truncateTasks");
        let digest_fn = get_fn("digestQueue");

        let init_val = context.eval("initQueue()").unwrap();
        context.set_linear_state_unique(&init_val).unwrap();
        drop(init_val);
        runtime.run_gc().unwrap();

        let base_snap = runtime.telemetry().unwrap();
        let base_objects = base_snap.live_objects;
        // 1 QueueModel + 2 TaskNode PackedStructs = 3 live PackedStructs initially
        let base_packed = base_snap.live_packed_structs;
        runtime.reset_telemetry().unwrap();

        // Execute 40 full cycles of push -> insert -> swap -> removeAt -> pop -> push*2 -> truncate(2)
        for cycle in 0..40i32 {
            context.step_linear(&push_fn, (3i32, 30 + cycle)).unwrap(); // len 3
            context
                .step_linear(&insert_fn, (1i32, 4i32, 40 + cycle))
                .unwrap(); // [1, 4, 2, 3], len 4
            context.step_linear(&swap_fn, (0i32, 3i32)).unwrap(); // [3, 4, 2, 1]
            context.step_linear(&remove_fn, (1i32,)).unwrap(); // [3, 2, 1], len 3
            context.step_linear(&pop_fn, ()).unwrap(); // [3, 2], len 2
            context.step_linear(&push_fn, (5i32, 50)).unwrap(); // len 3
            context.step_linear(&push_fn, (6i32, 60)).unwrap(); // len 4
            context.step_linear(&trunc_fn, (2i32,)).unwrap(); // [3, 2], len 2
            context.step_linear(&swap_fn, (0i32, 1i32)).unwrap(); // [2, 3], len 2
        }

        let after_snap = runtime.telemetry().unwrap();
        #[cfg(not(feature = "gc-stress"))]
        assert_eq!(after_snap.gc_collections, 0);
        assert_eq!(
            after_snap.saturated_allocs, 0,
            "E4 linear array ops must allocate 0 saturated arrays/elements: {after_snap:?}"
        );
        assert_eq!(after_snap.perceus_saturations, 0);
        assert_eq!(
            after_snap.live_objects, base_objects,
            "backing Array must be mutated in place with 0 array copies!"
        );
        assert_eq!(
            after_snap.live_packed_structs, base_packed,
            "pop, removeAt, and truncate must eagerly free removed unique TaskNode structs without GC!"
        );
        let final_digest: String = context.borrow_linear(&digest_fn, ()).unwrap();
        assert_eq!(final_digest, "3:68,3:69");

        // Part B: Perceus ON vs OFF differential equivalence across shared COW fallback,
        // `===` identity, `WeakMap`/`WeakRef`, `Proxy`, prototype accessors, custom iterators,
        // `async`/`await` thenables, negative/OOB indices, exception unwinding, and eval order!
        let diff_src = r#"
            interface Cell { k: number; v: string; }

            function opPush(a: Cell[], c: Cell): Cell[] { return [...a, c]; }
            function opPop(a: Cell[]): Cell[] { return a.slice(0, -1); }
            function opInsert(a: Cell[], i: number, c: Cell): Cell[] { return a.toSpliced(i, 0, c); }
            function opRemove(a: Cell[], i: number): Cell[] { return a.toSpliced(i, 1); }
            function opSwap(a: Cell[], i: number, j: number): Cell[] { return a.with(i, a[j]).with(j, a[i]); }
            function opTrunc(a: Cell[], n: number): Cell[] { return a.slice(0, n); }

            const log: string[] = [];

            // 1. Shared COW fallback + `===` identity + `WeakMap`/`WeakRef` preservation
            const wm = new WeakMap();
            const shared: Cell[] = [{ k: 1, v: "a" }, { k: 2, v: "b" }, { k: 3, v: "c" }];
            wm.set(shared, "orig-array");
            wm.set(shared[0], "orig-cell0");
            const wr = new WeakRef(shared);
            const p1 = opPush(shared, { k: 4, v: "d" });
            const p2 = opPop(shared);
            const p3 = opInsert(shared, -1, { k: 9, v: "z" });
            const p4 = opRemove(shared, 1);
            const p5 = opSwap(shared, 0, 2);
            const p6 = opTrunc(shared, -1);
            log.push(`cow:${p1 !== shared},${p2 !== shared},${p3 !== shared},${p4 !== shared},${p5 !== shared},${p6 !== shared}`);
            log.push(`orig:${shared.map(c => c.k).join(",")}|wm:${wm.get(shared)},${wm.get(p1[0])}|wr:${wr.deref() === shared}`);
            log.push(`res:${p1.map(c => c.k).join(",")}|${p2.map(c => c.k).join(",")}|${p3.map(c => c.k).join(",")}|${p4.map(c => c.k).join(",")}|${p5.map(c => c.k).join(",")}|${p6.map(c => c.k).join(",")}`);

            // 2. Boundary / negative / OOB indices on unique arrays
            log.push(`emptyPop:${opPop([]).length}|emptyRem:${opRemove([], 0).length}|oobIns:${opInsert([{ k: 1, v: "x" }], 99, { k: 2, v: "y" }).map(c => c.k).join(",")}`);
            try {
                opSwap([{ k: 1, v: "x" }], 0, 5);
                log.push("oobSwap:no-throw");
            } catch (e: any) {
                log.push(`oobSwap:${e.name}`);
            }

            // 3. Proxy receiver & custom Symbol.iterator fallback
            const proxyHits: string[] = [];
            const proxied = new Proxy([{ k: 7, v: "p" }, { k: 8, v: "q" }], {
                get(target, prop, recv) {
                    proxyHits.push(String(prop));
                    return Reflect.get(target, prop, recv);
                }
            });
            const viaProxy = opPop(proxied as Cell[]);
            log.push(`proxy:${viaProxy.map(c => c.k).join(",")}|hits:${proxyHits.includes("slice")}`);

            const customIterArr: any = [{ k: 1, v: "a" }];
            customIterArr[Symbol.iterator] = function* () {
                yield { k: 100, v: "custom1" };
                yield { k: 200, v: "custom2" };
            };
            const spreadCustom = opPush(customIterArr, { k: 300, v: "end" });
            log.push(`iter:${spreadCustom.map((c: Cell) => c.k).join(",")}`);

            // 4. Prototype accessor on Array.prototype index (sparse/holey vs dense)
            Object.defineProperty(Array.prototype, "1", {
                configurable: true,
                get() { return { k: 555, v: "proto" }; }
            });
            const holey: any = [{ k: 1, v: "h0" }, , { k: 3, v: "h2" }];
            log.push(`holey:${opPop(holey).map((c: Cell) => c.k).join(",")}`);
            delete (Array.prototype as any)["1"];

            // 5. Exception unwinding & evaluation order in `[...arr, sideEffect()]`
            const order: string[] = [];
            function mkArr(): Cell[] { order.push("arr"); return [{ k: 1, v: "a" }]; }
            function mkElem(fail: boolean): Cell {
                order.push("elem");
                if (fail) throw new Error("elem-fail");
                return { k: 2, v: "b" };
            }
            const okOrder = opPush(mkArr(), mkElem(false));
            try {
                opPush(mkArr(), mkElem(true));
            } catch (e: any) {
                order.push(`caught:${e.message}`);
            }
            log.push(`order:${order.join(">")}|len:${okOrder.length}`);

            // 6. async/await thenable interleaving unique array mutations
            const resultBox = { sync: log.join("|"), asyncOut: "" };
            async function runAsyncPipeline() {
                let acc: Cell[] = [{ k: 10, v: "s0" }];
                acc = opPush(acc, await Promise.resolve({ k: 20, v: "s1" }));
                acc = opInsert(acc, 1, await ({ then(r: any) { r({ k: 15, v: "mid" }); } } as any));
                acc = opSwap(acc, 0, 2);
                resultBox.asyncOut = acc.map(c => `${c.k}:${c.v}`).join(",");
            }
            runAsyncPipeline();
            resultBox
        "#;
        let rendered = assert_perceus_on_off_equal("perceus_ui_v1_e4_diff.ts", diff_src);
        assert!(
            rendered.contains("20:s1,15:mid,10:s0"),
            "expected async pipeline output in:\n{rendered}"
        );
    }

    #[test]
    fn perceus_ui_v1_telemetry_instruction_counter_and_oxc_fingerprint() {
        use quickjs_oxide::engine::api::image::{
            DebugInfoMode, ImageError, compile_script_image_with_reports, image_engine_fingerprint,
            peek_image_fingerprint,
        };

        // 1. E7 & E9: TelemetrySnapshot and executed_instructions counter
        let runtime = Runtime::new();
        let context = runtime.context();

        runtime.reset_telemetry().unwrap();
        assert_eq!(runtime.executed_instructions().unwrap(), 0);
        assert_eq!(runtime.telemetry().unwrap().executed_instructions, 0);

        let sum: i32 = context
            .eval_as(
                "function work(n) {\n\
                     let acc = 0;\n\
                     for (let i = 0; i < n; i = i + 1) {\n\
                         acc = acc + (i % 2 === 0 ? i : -1);\n\
                     }\n\
                     return acc;\n\
                 }\n\
                 work(50);",
            )
            .unwrap();
        assert_eq!(sum, 575);

        let insns_50 = runtime.executed_instructions().unwrap();
        let snap_50 = runtime.telemetry().unwrap();
        assert!(
            insns_50 > 150,
            "expected >150 executed bytecode instructions for 50-iteration loop, got {insns_50}"
        );
        assert_eq!(snap_50.executed_instructions, insns_50);
        assert!(snap_50.alloc_count > 0 && snap_50.alloc_bytes > 0);
        assert!(snap_50.live_bytes > 0 && snap_50.reserved_bytes >= snap_50.live_bytes);

        runtime.reset_executed_instructions().unwrap();
        assert_eq!(runtime.executed_instructions().unwrap(), 0);
        let _: i32 = context.eval_as("work(100)").unwrap();
        let insns_100 = runtime.executed_instructions().unwrap();
        assert!(
            insns_100 > insns_50 / 2,
            "100-iteration loop must record proportional instructions: {insns_100}"
        );

        // 2. E10: 32-byte `.oxc` semantic format fingerprint + `peek_image_fingerprint`
        let fp = image_engine_fingerprint();
        assert_ne!(
            fp, [0u8; 32],
            "32-byte fingerprint must be non-zero SHA-256"
        );

        let (bytes, _diags, _reports) = compile_script_image_with_reports(
            b"interface S { n: number; }\nfunction inc(s: S): S { return { n: s.n + 1 }; }\ninc({ n: 41 }).n;",
            "fp_bundle.ts",
            DebugInfoMode::StripSource,
            true,
            false,
            false,
            &[],
        )
        .unwrap();

        assert_eq!(peek_image_fingerprint(&bytes), Ok(fp));

        // Load & execute on a fresh `oxide_core::Runtime`
        let mut core_rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
        let ans = core_rt
            .run_image(&bytes)
            .expect("load_image")
            .expect("run_script");
        assert_eq!(ans.as_int32(), Some(42));

        // Corrupt 1 byte in `[12..44]` (fingerprint): `peek_image_fingerprint` reports the
        // mismatched 32-byte array before admission, and `ScriptImage::decode` rejects with `Fingerprint`!
        let mut wrong_fp = bytes.clone();
        wrong_fp[12] ^= 0xff;
        let peeked_wrong = peek_image_fingerprint(&wrong_fp).unwrap();
        assert_ne!(peeked_wrong, fp);
        assert_eq!(
            oxide_core::bytecode::image::ScriptImage::decode(&wrong_fp).err(),
            Some(ImageError::Fingerprint)
        );

        // Corrupt version `[4..6]`: rejected with `ImageError::Version`!
        let mut wrong_ver = bytes.clone();
        wrong_ver[4] = 4;
        wrong_ver[5] = 0;
        assert_eq!(
            peek_image_fingerprint(&wrong_ver),
            Err(ImageError::Version(4))
        );
    }
}

#[test]
fn root_exports_into_property_key_and_typed_call_helpers() {
    let runtime = quickjs_oxide::Runtime::new();
    let context = runtime.context();

    let answer: i32 = context.eval_as("6 * 7").unwrap();
    assert_eq!(answer, 42);

    let global = context.global_object().unwrap();
    context
        .eval(
            "function greet(name, times) { return ('hi ' + name + ' ').repeat(times).trim(); }\n\
             var box = { x: 10, items: ['zero', 'one'] };",
        )
        .unwrap();

    // `call_method` with `&str` method name and typed tuple arguments.
    let greeted: String = context.call_method(&global, "greet", ("Ada", 2)).unwrap();
    assert_eq!(greeted, "hi Ada hi Ada");

    // `get` and `set` with `&str`, `u32`, `usize`, `SymbolRef`, and `WellKnownSymbol`.
    let box_obj: quickjs_oxide::ObjectRef = context.get(&global, "box").unwrap();
    let x: i32 = context.get(&box_obj, "x").unwrap();
    assert_eq!(x, 10);
    assert!(context.set(&box_obj, "x", 99).unwrap());
    assert_eq!(context.get::<i32, _>(&box_obj, "x").unwrap(), 99);
    assert!(context.has_property(&box_obj, "x").unwrap());
    assert!(runtime.has_own_property(&box_obj, "x").unwrap());

    let items: quickjs_oxide::ObjectRef = context.get(&box_obj, "items").unwrap();
    let first: String = context.get(&items, 0u32).unwrap();
    let second: String = context.get(&items, 1usize).unwrap();
    assert_eq!((first.as_str(), second.as_str()), ("zero", "one"));
    assert!(
        context
            .get_property(&items, WellKnownSymbol::Iterator)
            .unwrap()
            .as_object()
            .is_some()
    );

    let tag = runtime
        .new_symbol(Some(JsString::from_static("secret")))
        .unwrap();
    assert!(context.set(&box_obj, &tag, "hidden").unwrap());
    let hidden: String = context.get(&box_obj, &tag).unwrap();
    assert_eq!(hidden, "hidden");
    assert!(runtime.delete_property(&box_obj, &tag).unwrap());
    assert!(!runtime.has_property(&box_obj, &tag).unwrap());

    // Cached `PropertyKey` works across repeated accesses and also falls back cleanly
    // when passed to a second runtime.
    let cached_key = runtime.intern_property_key("x").unwrap();
    for expected in 0..5 {
        context.set(&box_obj, &cached_key, expected).unwrap();
        assert_eq!(
            context.get::<i32, _>(&box_obj, &cached_key).unwrap(),
            expected
        );
    }
    let other_rt = quickjs_oxide::Runtime::new();
    let other_ctx = other_rt.context();
    let other_obj = other_ctx.new_object().unwrap();
    other_ctx.set(&other_obj, &cached_key, 777).unwrap();
    assert_eq!(
        other_ctx.get::<i32, _>(&other_obj, &cached_key).unwrap(),
        777
    );
}

#[test]
fn string_and_bigint_handles_avoid_reallocation_on_round_trip() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();

    // Allocate one large heap string (>22 inline limit) and one multi-limb BigInt in JS.
    let long_str = context.eval("'oxide-zero-copy-'.repeat(64)").unwrap();
    let big_val = context.eval("(1n << 200n) + 123456789n").unwrap();
    let short_big = context.eval("-42n").unwrap();
    assert_eq!(short_big.as_bigint().unwrap().as_i64(), Some(-42));

    // Pre-create the property keys so `strings.live` measures the values alone.
    context.set(&global, "sameStr", Value::Null).unwrap();
    context.set(&global, "sameBig", Value::Null).unwrap();
    context.set(&global, "shortBig", Value::Null).unwrap();
    runtime.run_gc().unwrap();
    let before = runtime.memory_report().unwrap();

    // Passing the lifted String and BigInt back into the same runtime reuses
    // their existing core records without allocating new string/bigint slots.
    for _ in 0..10 {
        context.set(&global, "sameStr", &long_str).unwrap();
        context.set(&global, "sameBig", &big_val).unwrap();
    }
    context.set(&global, "shortBig", &short_big).unwrap();
    let after = runtime.memory_report().unwrap();
    assert_eq!(
        after.strings.live, before.strings.live,
        "round-tripping a lifted heap string must not allocate a duplicate StringRecord"
    );
    assert_eq!(
        after.bigints.live,
        before.bigints.live + 1,
        "only the short i64 BigInt allocates a core record; the lifted multi-limb BigInt is reused"
    );
    assert!(
        context
            .eval_as::<bool>("sameStr === 'oxide-zero-copy-'.repeat(64) && sameBig === (1n << 200n) + 123456789n && shortBig === -42n")
            .unwrap()
    );

    // Values remain usable in another runtime and after the original runtime drops.
    let other = Runtime::new();
    let other_ctx = other.context();
    let other_global = other_ctx.global_object().unwrap();
    other_ctx
        .set(&other_global, "copiedStr", &long_str)
        .unwrap();
    other_ctx.set(&other_global, "copiedBig", &big_val).unwrap();
    drop(context);
    drop(runtime);
    assert_eq!(
        long_str.as_js_string().unwrap().to_utf8_lossy(),
        "oxide-zero-copy-".repeat(64)
    );
    assert!(
        other_ctx
            .eval_as::<bool>("copiedStr.length === 1024 && copiedBig === (1n << 200n) + 123456789n")
            .unwrap()
    );
}

#[cfg(all(feature = "typescript", not(feature = "f32")))]
#[test]
fn ts_f32_annotation_falls_back_to_number_without_f32_feature() {
    use quickjs_oxide::EvalOptions;
    let ts_src = r#"
        type f32 = number;
        const arr = new Float32Array([1.5, 2.5]);
        function add(a: f32, b: f32, buf: Float32Array): f32 {
            return a + b + buf[0] + buf[1];
        }
        globalThis.fallbackOut = add(1.25, 2.75, arr);
    "#;
    let rt = Runtime::new();
    let disasm = rt.disassemble(ts_src.as_bytes(), "fallback.ts").unwrap();
    assert!(!disasm.contains("F32"), "unexpected F32 opcode:\n{disasm}");
    let ctx = rt.context();
    let opts = EvalOptions::new("fallback.ts").typescript();
    ctx.eval_with_options(ts_src, &opts).unwrap();
    let out: f64 = ctx.eval_as("fallbackOut").unwrap();
    assert!((out - 8.0).abs() < 1e-9);
}

#[cfg(feature = "f32")]
#[test]
fn perceus_f32_unboxed_registers_and_float32array() {
    use quickjs_oxide::engine::api::image::compile_script_image_with_ts;
    use quickjs_oxide::{DebugInfoMode, EvalOptions};

    let ts_src = r#"
        type f32 = number;

        const px = new Float32Array(8);
        const py = new Float32Array(8);
        const dens = new Float32Array(8);
        const levels = new Int32Array(8);

        for (let i = 0; i < 8; i = i + 1) {
            px[i] = 10.0 + i * 5.5;
            py[i] = 20.0 - i * 3.25;
        }

        function stepSph(dt: f32, gx: f32, invH: f32): f32 {
            let total: f32 = 0;
            for (let i = 0; i < 8; i = i + 1) {
                const xi: f32 = px[i] + gx * dt;
                px[i] = xi;
                dens[i] = 0;
            }
            for (let i = 0; i < 8; i = i + 1) {
                const xi: f32 = px[i];
                const yi: f32 = py[i];
                let di: f32 = dens[i];
                for (let j = i + 1; j < 8; j = j + 1) {
                    const dx: f32 = px[j] - xi;
                    const dy: f32 = py[j] - yi;
                    const d2: f32 = dx * dx + dy * dy;
                    if (d2 < 900.0 && d2 > 0.0001) {
                        const q: f32 = 1.0 - Math.sqrt(d2) * invH;
                        const q2: f32 = q * q;
                        di = di + q2;
                        dens[j] = dens[j] + q2;
                    }
                }
                dens[i] = di;
                levels[i] = (Math.round(di * 10.0) | 0);
                total = total + di;
            }
            return total;
        }

        function checkEdges(uptimeMs: number): string {
            const zNeg: f32 = Math.round(-0.5);
            const signOk = 1 / zNeg === -Infinity;
            const nanVal: f32 = px[99]; // out-of-bounds Float32Array -> NaN
            px[99] = 42.0; // out-of-bounds write ignored
            let nanBranch = "ok";
            if (nanVal < 1.0) nanBranch = "bad_lt";
            if (nanVal >= 1.0) nanBranch = "bad_gte";
            if (nanVal === nanVal) nanBranch = "bad_eq";
            if (!(nanVal !== nanVal)) nanBranch = "bad_neq";
            const neg: f32 = -Math.abs(-3.5);
            const mm: f32 = Math.min(Math.max(neg, -2.25), 5.0);
            const strMix = "v=" + mm;
            // 64-bit f64 Math.floor in the same function must keep full 53-bit precision!
            const sec64 = Math.floor(uptimeMs / 1000);
            let caught = "";
            try {
                const keepLive: f32 = mm * 2.0;
                if (keepLive < 0) {
                    throw new Error("boom:" + keepLive);
                }
            } catch (e: any) {
                caught = e.message;
            }
            const tot = stepSph(0.016, 9.8, 1.0 / 30.0);
            // Slow-path fallbacks: Proxy / plain array typed as Float32Array, missing/coerced f32 args, trig & rounding
            function polyArr(arr: Float32Array, scale: f32): f32 {
                arr[0] = (arr[0] + 1.25) * scale;
                return arr[0];
            }
            const proxyBacking = new Float32Array([2.75]);
            const proxied: any = new Proxy(proxyBacking, {});
            const proxyOut = polyArr(proxied, "2" as any);
            const undefArg = polyArr(proxyBacking, undefined as any);
            const trig: f32 = Math.atan2(Math.sin(0.5), Math.cos(0.5)) + Math.ceil(-1.2) + Math.trunc(-2.9);
            return `${signOk}|${nanBranch}|${strMix}|${sec64}|${caught}|${tot.toFixed(4)}|${levels[0]},${levels[3]}|${proxyOut}|${Number.isNaN(undefArg)}|${trig.toFixed(3)}`;
        }

        async function asyncF32(x: f32): Promise<f32> {
            let acc: f32 = x * 1.5;
            const delta: number = await Promise.resolve(2.25);
            acc = acc + delta;
            return acc;
        }

        let asyncOut = 0;
        asyncF32(4.0).then((v) => { asyncOut = v; });

        checkEdges(1765432198765)
    "#;

    let rt = Runtime::new();
    let disasm = rt.disassemble(ts_src.as_bytes(), "sph_f32.ts").unwrap();
    for expected_op in [
        "GetF32Elem",
        "SetF32Elem",
        "F32Binary",
        "F32Unary",
        "JCmpF32",
    ] {
        assert!(
            disasm.contains(expected_op),
            "expected {expected_op} in disassembly:\n{disasm}"
        );
    }

    let run_mode = |perceus: bool| -> String {
        let r = Runtime::new();
        let c = r.context();
        let opts = EvalOptions::new("sph_f32.ts")
            .typescript()
            .with_perceus(perceus);
        let v = c.eval_with_options(ts_src, &opts).unwrap();
        r.run_jobs().unwrap();
        let async_v: f64 = c.eval_as("asyncOut").unwrap();
        assert!(
            (async_v - 8.25).abs() < 1e-6,
            "asyncF32 mismatch: {async_v}"
        );
        v.as_js_string().unwrap().to_utf8_lossy()
    };
    let out_on = run_mode(true);
    let out_off = run_mode(false);
    assert_eq!(out_on, out_off, "Perceus ON vs OFF mismatch on f32");
    assert!(
        out_on.starts_with("true|ok|v=-2.25|1765432198|boom:-4.5|")
            && out_on.ends_with("|8|true|-2.500"),
        "unexpected output: {out_on}"
    );

    // Also verify `.oxc` bytecode image encode + decode round-trip!
    let image = compile_script_image_with_ts(
        ts_src.as_bytes(),
        "sph_f32.ts",
        DebugInfoMode::StripSource,
        true,
    )
    .unwrap();
    let rt2 = Runtime::new();
    let ctx2 = rt2.context();
    let img_val = ctx2.eval_image_bytes(&image).unwrap();
    assert_eq!(img_val.as_js_string().unwrap().to_utf8_lossy(), out_on);
}

#[test]
fn perceus_step_linear_atomic_isolates_typed_array_collections_and_custom_prototype() {
    use quickjs_oxide::{CallableRef, EvalOptions};

    let (_rt, ctx) = runtime();
    ctx.eval_with_options(
        r#"
        const protoBase = { tag: 0 };
        const protoMid = Object.create(protoBase);
        protoMid.mid = 10;

        function makeState() {
            const rawBuf = new ArrayBuffer(16);
            const viewA = new Int32Array(rawBuf, 0, 2);
            const viewB = new Int32Array(rawBuf, 0, 2);
            const dv = new DataView(rawBuf);
            viewA[0] = 0;
            const s = Object.create(protoMid);
            s.arr = viewA;
            s.alias = viewB;
            s.dv = dv;
            s.map = new Map([["k", 1]]);
            s.set = new Set([10]);
            s.date = new Date(1000);
            s.re = /abc/g;
            return s;
        }

        function mutateThenThrow(s) {
            s.arr[0] = 42;
            s.dv.setInt32(4, 99, true);
            s.map.set("k", 777);
            s.set.add(20);
            s.date.setTime(9999);
            s.re.lastIndex = 3;
            Object.getPrototypeOf(s).mid = 88;
            Object.getPrototypeOf(Object.getPrototypeOf(s)).tag = 42;
            throw new Error("atomic rollback probe");
        }

        function mutateAndCommit(s) {
            // Two views over the same ArrayBuffer remain aliased in the clone!
            s.arr[0] = 42;
            if (s.alias[0] !== 42) throw new Error("buffer alias lost");
            s.map.set("k", 777);
            Object.getPrototypeOf(Object.getPrototypeOf(s)).tag = 55;
            return s;
        }

        function readState(s) {
            const pMid = Object.getPrototypeOf(s);
            const pBase = Object.getPrototypeOf(pMid);
            return [
                s.arr[0],
                s.dv.getInt32(4, true),
                s.map.get("k"),
                s.set.size,
                s.date.getTime(),
                s.re.lastIndex,
                pMid.mid,
                pBase.tag,
            ].join(",");
        }
        "#,
        &EvalOptions::new("atomic_iso.js").with_perceus(true),
    )
    .unwrap();

    let global = ctx.global_object().unwrap();
    let make_fn: CallableRef = ctx.get(&global, "makeState").unwrap();
    let throw_fn: CallableRef = ctx.get(&global, "mutateThenThrow").unwrap();
    let commit_fn: CallableRef = ctx.get(&global, "mutateAndCommit").unwrap();
    let read_fn: CallableRef = ctx.get(&global, "readState").unwrap();

    let init_val = ctx.call(&make_fn, Value::Undefined, &[]).unwrap();
    ctx.set_linear_state_cloned(&init_val).unwrap();
    let before: String = ctx.borrow_linear(&read_fn, ()).unwrap();
    assert_eq!(before, "0,0,1,1,1000,0,10,0");

    // Step mutates TypedArray, DataView, Map, Set, Date, RegExp, and 2-level custom prototype,
    // then throws: original linear state must remain completely untouched.
    assert!(ctx.step_linear_atomic(&throw_fn, ()).is_err());
    let after_rollback: String = ctx.borrow_linear(&read_fn, ()).unwrap();
    assert_eq!(
        after_rollback, "0,0,1,1,1000,0,10,0",
        "atomic rollback leaked mutations into original state"
    );

    // Positive control: committing step updates the linear state cleanly.
    ctx.step_linear_atomic(&commit_fn, ()).unwrap();
    let after_commit: String = ctx.borrow_linear(&read_fn, ()).unwrap();
    assert_eq!(after_commit, "42,0,777,1,1000,0,10,55");
}

#[test]
fn perceus_non_retaining_host_callee_and_scope_never_panic() {
    let (_rt, ctx) = runtime();
    let global = ctx.global_object().unwrap();

    // 1. Calling `scope.callee()` inside a non-retaining host callback must not panic.
    let callee_fn = ctx
        .new_function(
            FunctionOptions::new("inspectCallee")
                .length(1)
                .non_retaining(true),
            |scope: &mut quickjs_oxide::Scope<'_>| {
                let c = scope.callee();
                let name: String = scope.get(c.as_object(), "name")?;
                let arg0 = scope.arg(0);
                let s = arg0
                    .as_js_string()
                    .map(|x| x.to_utf8_lossy())
                    .unwrap_or_default();
                Ok(Value::from(
                    JsString::try_from_utf8(&format!("{name}:{s}")).unwrap(),
                ))
            },
        )
        .unwrap();
    ctx.set(&global, "inspectCallee", callee_fn).unwrap();

    // 2. Calling `scope.new_object()` / `scope.global_object()` inside a non-retaining
    // callback returns an error cleanly instead of panicking on `hold()`.
    let obj_fn = ctx
        .new_function(
            FunctionOptions::new("tryAllocObj").non_retaining(true),
            |scope: &mut quickjs_oxide::Scope<'_>| {
                let g = scope.global_object()?;
                Ok(Value::Object(g))
            },
        )
        .unwrap();
    ctx.set(&global, "tryAllocObj", obj_fn).unwrap();

    let out: String = ctx
        .eval_as(
            r#"
            const ok = inspectCallee("hello");
            let caught = "";
            try { tryAllocObj(); } catch (e) { caught = String(e); }
            let caughtArg = "";
            try { inspectCallee({ a: 1 }); } catch (e) { caughtArg = String(e); }
            `${ok}|${caught.includes("non-retaining")}|${caughtArg.includes("non-retaining")}`
            "#,
        )
        .unwrap();
    assert_eq!(out, "inspectCallee:hello|true|true");
}

#[test]
fn perceus_array_with_eval_order_matches_off() {
    use quickjs_oxide::EvalOptions;

    let src = r#"
        function runCase() {
            const log: string[] = [];
            const arr = [10, 20, 30];
            Object.defineProperty(arr, "with", {
                configurable: true,
                get() {
                    log.push("get-with");
                    return Array.prototype.with;
                },
            });
            function nextIdx() {
                log.push("idx");
                return 1;
            }
            function nextVal() {
                log.push("val");
                arr[0] = 99;
                return 200;
            }
            const out = arr.with(nextIdx(), nextVal());
            return `${log.join(",")}|${out.join(",")}`;
        }
        runCase()
    "#;
    let eval = |perceus: bool| -> String {
        let (_rt, ctx) = runtime();
        let opts = EvalOptions::new("arr_with_order.ts")
            .typescript()
            .with_perceus(perceus);
        ctx.eval_with_options(src, &opts)
            .unwrap()
            .as_js_string()
            .unwrap()
            .to_utf8_lossy()
    };
    let on = eval(true);
    let off = eval(false);
    assert_eq!(on, off, "Array.with() eval order diverged under Perceus");
    assert_eq!(on, "get-with,idx,val|99,200,30");
}

#[test]
fn typed_array_inline_cache_all_kinds_offsets_oob_and_inc_get() {
    let (_rt, ctx) = runtime();
    let out: String = ctx
        .eval_as(
            r#"
            (function () {
                const buf = new ArrayBuffer(64);
                const i8 = new Int8Array(buf, 0, 8);
                const u8 = new Uint8Array(buf, 8, 8);
                const u8c = new Uint8ClampedArray(buf, 16, 8);
                const i16 = new Int16Array(buf, 24, 4);
                const u16 = new Uint16Array(buf, 32, 4);
                const i32 = new Int32Array(buf, 40, 2);
                const u32 = new Uint32Array(buf, 48, 2);
                const f32 = new Float32Array(buf, 16, 6);
                const f64 = new Float64Array(buf, 0, 4);

                i8[0] = -128; i8[7] = 127;
                u8[0] = 255; u8[7] = 42;
                u8c[0] = -5; u8c[1] = 300; u8c[2] = 128.5;
                i16[0] = -32768; i16[3] = 32767;
                u16[0] = 65535; u16[3] = 1000;
                i32[0] = -2147483648; i32[1] = 123456789;
                u32[0] = 4294967295; u32[1] = 7;

                if (i8[0] !== -128 || i8[7] !== 127) return "fail-i8";
                if (u8[0] !== 255 || u8[7] !== 42) return "fail-u8";
                if (u8c[0] !== 0 || u8c[1] !== 255 || u8c[2] !== 128) return "fail-u8c";
                if (i16[0] !== -32768 || i16[3] !== 32767) return "fail-i16";
                if (u16[0] !== 65535 || u16[3] !== 1000) return "fail-u16";
                if (i32[0] !== -2147483648 || i32[1] !== 123456789) return "fail-i32";
                if (u32[0] !== 4294967295 || u32[1] !== 7) return "fail-u32";

                // Float16Array, BigInt64Array, BigUint64Array
                const f16 = new Float16Array(4);
                f16[0] = 1.5; f16[3] = -2.25;
                if (f16[0] !== 1.5 || f16[3] !== -2.25) return "fail-f16";

                const bi64 = new BigInt64Array(4);
                bi64[0] = -9007199254740993n; bi64[3] = 123n;
                if (bi64[0] !== -9007199254740993n || bi64[3] !== 123n) return "fail-bi64";

                const bu64 = new BigUint64Array(4);
                bu64[0] = 18446744073709551615n; bu64[2] = 42n;
                if (bu64[0] !== 18446744073709551615n || bu64[2] !== 42n) return "fail-bu64";

                // Subview with non-zero byteOffset + OOB read/write isolation
                const raw = new Float32Array(10);
                for (let i = 0; i < 10; i++) raw[i] = i + 1;
                const sub = raw.subarray(3, 7); // elements [4, 5, 6, 7]
                if (sub[-1] !== undefined || sub[4] !== undefined || sub[100] !== undefined) {
                    return "fail-oob-read";
                }
                sub[-1] = 999;
                sub[4] = 888;
                if (raw[2] !== 3 || raw[7] !== 8) return "fail-oob-write-clobber";
                sub[0] = 40;
                sub[3] = 70;
                if (raw[3] !== 40 || raw[6] !== 70) return "fail-sub-write";

                // Float32 hot arithmetic loop (exercises GetF32Elem/SetF32Elem under --features f32)
                const src = new Float32Array(64);
                const dst = new Float32Array(64);
                for (let i = 0; i < 64; i++) src[i] = i * 0.5;
                for (let i = 0; i < 64; i++) dst[i] = src[i] * 2.0 + 1.0;
                if (dst[0] !== 1 || dst[63] !== 64) return "fail-f32-loop";

                // IncGetElem (`ta[i++]`) over multiple element kinds including OOB step
                let f32Sum = 0;
                let idx = 0;
                while (idx < 4) f32Sum += sub[idx++];
                if (f32Sum !== 40 + 5 + 6 + 70) return "fail-inc-get-f32:" + f32Sum;
                if (sub[idx++] !== undefined) return "fail-inc-get-oob";

                let u8Sum = 0;
                let j = 0;
                while (j < u8.length) u8Sum += u8[j++];
                if (u8Sum !== 255 + 42) return "fail-inc-get-u8:" + u8Sum;

                let biSum = 0n;
                let k = 0;
                while (k < bi64.length) biSum += bi64[k++];
                if (biSum !== -9007199254740993n + 123n) return "fail-inc-get-bi64";

                // Float64 write/read
                f64[0] = Math.PI;
                f64[3] = -0.125;
                if (f64[0] !== Math.PI || f64[3] !== -0.125) return "fail-f64";

                // Silence unused-var lint on f32
                f32[0] = 3.5;
                if (f32[0] !== 3.5) return "fail-f32-sub";

                return "ok";
            })()
            "#,
        )
        .unwrap();
    assert_eq!(out, "ok");
}

#[test]
fn typed_array_inline_cache_detach_transfer_resize_and_rewarm() {
    let (_rt, ctx) = runtime();
    let out: String = ctx
        .eval_as(
            r#"
            (function () {
                // 1. transfer() invalidates View cache immediately (GetElem, SetElem, IncGetElem)
                const b1 = new ArrayBuffer(16);
                const v1 = new Float32Array(b1);
                v1[0] = 1.5; v1[1] = 2.5; v1[2] = 3.5; v1[3] = 4.5;
                if (v1[0] !== 1.5 || v1[3] !== 4.5) return "fail-v1-init";

                // A completely unrelated live TypedArray to verify re-warming after buffer_epoch bump
                const liveBuf = new ArrayBuffer(32);
                const liveView = new Float32Array(liveBuf, 4, 6);
                for (let i = 0; i < liveView.length; i++) liveView[i] = i + 10;

                const moved = b1.transfer();
                if (v1[0] !== undefined || v1[1] !== undefined) return "fail-detached-read";
                v1[0] = 99;
                let p = 0;
                if (v1[p++] !== undefined) return "fail-detached-inc-get";
                const movedView = new Float32Array(moved);
                if (movedView[0] !== 1.5 || movedView[3] !== 4.5) return "fail-moved-read";

                // transferToFixedLength also detaches moved
                const fixed = moved.transferToFixedLength(16);
                if (movedView[0] !== undefined) return "fail-transfer-fixed-detach";
                if (new Float32Array(fixed)[1] !== 2.5) return "fail-fixed-read";

                // Unrelated liveView misses cache once due to buffer_epoch bump, re-warms, and keeps working
                let sum = 0;
                for (let r = 0; r < 10; r++) {
                    for (let i = 0; i < liveView.length; i++) {
                        liveView[i] = liveView[i] + 1;
                        sum += liveView[i];
                    }
                }
                if (liveView[0] !== 20 || liveView[5] !== 25 || !(sum > 0)) {
                    return "fail-live-rewarm";
                }

                // 2. Resizable ArrayBuffer: fixed-length view + length-tracking view
                const rab = new ArrayBuffer(32, { maxByteLength: 64 });
                const fixedSub = new Float32Array(rab, 8, 4); // bytes [8..24)
                const autoSub = new Float32Array(rab, 8);     // length-tracking from byte 8
                for (let i = 0; i < 4; i++) fixedSub[i] = (i + 1) * 10;
                if (autoSub.length !== 6 || autoSub[0] !== 10 || autoSub[3] !== 40) {
                    return "fail-rab-init";
                }

                // Shrink below fixedSub's end (byte 24): fixedSub becomes OOB; autoSub shrinks to 2
                rab.resize(16);
                if (fixedSub[0] !== undefined || fixedSub[3] !== undefined) {
                    return "fail-rab-shrink-fixed-read";
                }
                fixedSub[0] = 777; // OOB write must be ignored
                if (autoSub.length !== 2 || autoSub[0] !== 10 || autoSub[1] !== 20 || autoSub[2] !== undefined) {
                    return "fail-rab-shrink-auto";
                }

                // Grow back above byte 24: fixedSub comes back in-bounds and re-warms!
                rab.resize(40);
                if (fixedSub[0] !== 10 || fixedSub[1] !== 20 || fixedSub[2] !== 0 || fixedSub[3] !== 0) {
                    return "fail-rab-grow-fixed-read";
                }
                fixedSub[2] = 33;
                fixedSub[3] = 44;
                if (autoSub.length !== 8 || autoSub[2] !== 33 || autoSub[3] !== 44) {
                    return "fail-rab-grow-auto";
                }

                // 3. SharedArrayBuffer (never cached as non-shared): fixed & growable
                const sab = new SharedArrayBuffer(16, { maxByteLength: 32 });
                const si32 = new Int32Array(sab);
                si32[0] = 11; si32[3] = 44;
                if (si32[0] !== 11 || si32[3] !== 44 || si32[4] !== undefined) {
                    return "fail-sab-init";
                }
                sab.grow(24);
                si32[5] = 66;
                if (si32.length !== 6 || si32[5] !== 66) return "fail-sab-grow";

                return "ok";
            })()
            "#,
        )
        .unwrap();
    assert_eq!(out, "ok");
}
