//! Lazy builtin methods through the source-free embedding API.

use oxide_core::{
    HeapError, Intrinsic, ObjectId, PropertyDescriptor, PropertyFlags, PropertyKey, Runtime,
    RuntimeConfig, Throw, Value,
};

fn key(runtime: &mut Runtime, name: &str) -> PropertyKey {
    runtime.heap_mut().property_key(name).unwrap()
}

fn math(runtime: &mut Runtime) -> ObjectId {
    let global = runtime.global_object();
    let name = key(runtime, "Math");
    runtime
        .get(global, name, Value::object(global))
        .unwrap()
        .as_object()
        .unwrap()
}

fn pending(runtime: &Runtime, object: ObjectId, key: PropertyKey) -> bool {
    runtime
        .heap()
        .lookup_own(object, key)
        .unwrap()
        .1
        .has(PropertyFlags::AUTOINIT)
}

#[test]
fn low_memory_defers_methods_without_changing_the_default_realm() {
    let normal = RuntimeConfig::default();
    let low = RuntimeConfig::low_memory();
    assert!(!normal.lazy_builtins);
    assert!(!RuntimeConfig::from(low.options).lazy_builtins);
    assert!(low.lazy_builtins);
    let eager = Runtime::with_config(low.with_lazy_builtins(false)).unwrap();
    let mut runtime = Runtime::with_config(low).unwrap();
    let initial = runtime.memory_report();
    assert!(initial.functions.live < eager.memory_report().functions.live);
    assert!(initial.reserved_bytes() < eager.memory_report().reserved_bytes());

    let object = math(&mut runtime);
    let abs = key(&mut runtime, "abs");
    let floor = key(&mut runtime, "floor");
    assert!(pending(&runtime, object, abs));
    let first = runtime.get(object, abs, Value::object(object)).unwrap();
    assert!(runtime.is_callable(first));
    assert_eq!(runtime.get(object, abs, Value::object(object)), Ok(first));
    assert!(pending(&runtime, object, floor));
    assert_eq!(
        runtime.memory_report().functions.live,
        initial.functions.live + 1
    );
}

#[test]
fn separate_method_groups_can_be_deferred_on_the_same_holder() {
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    let map = rt.intrinsic(Intrinsic::MapPrototype);
    let get = key(&mut rt, "get");
    let keys = key(&mut rt, "keys");
    let entries = key(&mut rt, "entries");
    // An accessor separates the two groups. The iterator alias needs
    // entries at startup even though its neighbors are still deferred.
    assert!(pending(&rt, map, get));
    assert!(pending(&rt, map, keys));
    assert!(!pending(&rt, map, entries));
    let value = rt.get(map, keys, Value::object(map)).unwrap();
    assert!(rt.is_callable(value));
    assert!(pending(&rt, map, get));
    rt.run_gc();
    assert_eq!(rt.get(map, keys, Value::object(map)), Ok(value));
    let boolean = rt.intrinsic(Intrinsic::BooleanPrototype);
    let value_of = key(&mut rt, "valueOf");
    assert!(pending(&rt, boolean, value_of));
    rt.heap_mut().verify();
}

#[test]
fn explicit_options_override_the_preset_and_only_a_value_read_resolves_a_method() {
    for config in [RuntimeConfig::default(), RuntimeConfig::low_memory()] {
        let mut eager = Runtime::with_config(config.with_lazy_builtins(false)).unwrap();
        let object = math(&mut eager);
        let abs = key(&mut eager, "abs");
        assert!(!pending(&eager, object, abs));

        let mut runtime = Runtime::with_config(config.with_lazy_builtins(true)).unwrap();
        let object = math(&mut runtime);
        let abs = key(&mut runtime, "abs");
        assert!(runtime.has_property(object, abs).unwrap());
        assert!(runtime.has_own_property(object, abs).unwrap());
        let keys = runtime.own_property_keys(object).unwrap();
        assert!(keys.contains(&abs));
        assert!(pending(&runtime, object, abs));

        runtime.run_gc();
        let descriptor = runtime.get_own_property(object, abs).unwrap().unwrap();
        let function = descriptor.value.unwrap();
        assert!(runtime.is_callable(function));
        assert!(!runtime.is_constructor(function));
        assert_eq!(
            descriptor,
            PropertyDescriptor {
                value: Some(function),
                writable: Some(true),
                enumerable: Some(false),
                configurable: Some(true),
                ..Default::default()
            }
        );
        assert!(!pending(&runtime, object, abs));
        runtime.run_gc();
        runtime.heap_mut().verify();
        assert_eq!(
            runtime.get(object, abs, Value::object(object)),
            Ok(function)
        );
        assert_eq!(runtime.own_property_keys(object).unwrap(), keys);
        assert_eq!(
            runtime.call(function, Value::UNDEFINED, &[Value::int32(-42)]),
            Ok(Value::int32(42))
        );
    }
}

#[test]
fn a_failed_first_read_leaves_the_method_retryable_and_replacement_needs_no_function() {
    let mut config = RuntimeConfig::low_memory();
    config.options.heap.max_bytes = 1;
    assert!(matches!(
        Runtime::with_config(config),
        Err(HeapError::OutOfMemory)
    ));
    config.options.heap.max_bytes = 128 << 10;
    let mut runtime = Runtime::with_config(config).unwrap();
    let object = math(&mut runtime);
    let abs = key(&mut runtime, "abs");
    let ceil = key(&mut runtime, "ceil");
    let floor = key(&mut runtime, "floor");
    let oom = Throw(Value::object(
        runtime.intrinsic(Intrinsic::OutOfMemoryError),
    ));
    let roots = runtime.heap_mut().roots().len();
    // Tighten the cap below the installed realm to force the next allocation
    // to fail, even if all arenas have spare slots.
    runtime.heap_mut().gc_mut().limits.max_bytes = 1;
    assert_eq!(runtime.get(object, abs, Value::object(object)), Err(oom));
    assert_eq!(runtime.get_own_property(object, abs), Err(oom));
    assert_eq!(runtime.heap_mut().roots().len(), roots);
    assert!(pending(&runtime, object, abs));
    assert!(
        runtime
            .set(object, ceil, Value::TRUE, Value::object(object))
            .unwrap()
    );
    assert!(runtime.delete_property(object, floor).unwrap());

    runtime.heap_mut().gc_mut().limits.max_bytes = config.options.heap.max_bytes;
    runtime.run_gc();
    runtime.heap_mut().verify();
    assert_eq!(
        runtime.get(object, ceil, Value::object(object)),
        Ok(Value::TRUE)
    );
    assert!(!runtime.has_own_property(object, floor).unwrap());
    let function = runtime.get(object, abs, Value::object(object)).unwrap();
    assert!(runtime.is_callable(function));
    assert_eq!(runtime.heap_mut().roots().len(), roots);
    assert_eq!(
        runtime.memory_report().reserved_bytes(),
        runtime.heap().bytes()
    );
    assert!(runtime.heap().bytes() <= config.options.heap.max_bytes);
}

#[test]
fn a_table_does_not_root_its_holder_or_methods() {
    let mut runtime = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    let global = runtime.global_object();
    let name = key(&mut runtime, "Math");
    let object = math(&mut runtime);
    let abs = key(&mut runtime, "abs");
    let method = runtime.get(object, abs, Value::object(object)).unwrap();
    assert!(runtime.delete_property(global, name).unwrap());
    runtime.run_gc();
    runtime.heap_mut().verify();
    assert!(!runtime.heap().is_live(Value::object(object)));
    assert!(!runtime.heap().is_live(method));
    assert_eq!(
        runtime.memory_report().reserved_bytes(),
        runtime.heap().bytes()
    );
}
