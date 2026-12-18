//! The memory report reads the heap without a collection, its reserved total is
//! what the cap compares against, and its live counts follow a known object
//! graph exactly. Passes under `--features gc-stress`.

use oxide_core::{Intrinsic, Runtime, RuntimeConfig, RuntimeOptions, Value};

#[test]
fn a_low_memory_realm_fits_a_small_cap_with_all_intrinsics_installed() {
    let mut config = RuntimeConfig::low_memory();
    config.options.heap.max_bytes = 160 << 10;
    let mut runtime = Runtime::with_config(config).expect("initialize under the cap");
    let before = runtime.memory_report();
    assert!(before.reserved_bytes() <= config.options.heap.max_bytes);
    let ids: Vec<_> = Intrinsic::ALL
        .iter()
        .map(|&name| (name, runtime.intrinsic(name)))
        .collect();
    for &(name, id) in &ids {
        assert_eq!(runtime.realm().intrinsic(name), id);
        assert_eq!(runtime.native_cx().intrinsic(name), id);
        assert!(runtime.heap().is_live(Value::object(id)), "{name:?}");
    }

    // Raw heap reads cannot resolve a lazy placeholder or invoke a getter.
    let key = |rt: &mut Runtime, name: &str| {
        rt.key_from_units(&name.encode_utf16().collect::<Vec<_>>())
            .unwrap()
    };
    let buffer = key(&mut runtime, "ArrayBuffer");
    let proto = key(&mut runtime, "prototype");
    let constructor = runtime
        .heap()
        .get_property(runtime.global_object(), buffer)
        .unwrap()
        .as_object()
        .unwrap();
    let prototype = runtime.intrinsic(Intrinsic::ArrayBufferPrototype);
    assert_eq!(
        runtime.heap().get_property(constructor, proto),
        Some(Value::object(prototype))
    );

    runtime.run_gc();
    for (name, id) in ids {
        assert_eq!(runtime.intrinsic(name), id);
        assert!(runtime.heap().is_live(Value::object(id)), "{name:?}");
    }
    assert!(runtime.memory_report().reserved_bytes() <= config.options.heap.max_bytes);
}

#[test]
fn the_report_matches_the_heap_and_a_known_graph() {
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    runtime.run_gc();
    let before = runtime.memory_report();
    assert_eq!(before.reserved_bytes(), runtime.heap().bytes());
    let mut handles = Vec::new();
    for _ in 0..500 {
        let object = runtime.new_object().unwrap();
        handles.push(runtime.hold(Value::object(object)));
    }
    let array = runtime.new_array(8).unwrap();
    handles.push(runtime.hold(Value::object(array)));
    let report = runtime.memory_report();
    // The report itself never collects.
    assert_eq!(report.gc.collections, runtime.heap().gc().stats.collections);
    runtime.run_gc();
    let after = runtime.memory_report();
    assert_eq!(after.objects.live, before.objects.live + 501);
    assert_eq!(after.reserved_bytes(), runtime.heap().bytes());
    assert!(after.values.used_slots >= before.values.used_slots + 8);
    for handle in handles {
        runtime.release(handle);
    }
    runtime.run_gc();
    let freed = runtime.memory_report();
    assert_eq!(freed.objects.live, before.objects.live);
    assert_eq!(freed.reserved_bytes(), runtime.heap().bytes());
}

#[test]
fn the_reserved_total_counts_regexp_programs() {
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let key = runtime.heap_mut().property_key("RegExp").unwrap();
    let constructor = runtime
        .heap()
        .get_property(runtime.global_object(), key)
        .unwrap();
    let pattern = runtime.heap_mut().alloc_string("a+(b|c)*").unwrap();
    let regexp = runtime
        .call(constructor, Value::UNDEFINED, &[Value::string(pattern)])
        .unwrap();
    let handle = runtime.hold(regexp);
    runtime.run_gc();
    let report = runtime.memory_report();
    assert_eq!(report.code.regexp_programs, 1);
    assert!(report.code.regexp_bytes > 0);
    assert_eq!(report.reserved_bytes(), runtime.heap().bytes());
    runtime.release(handle);
    runtime.run_gc();
    let freed = runtime.memory_report();
    assert_eq!(freed.code.regexp_programs, 0);
    assert_eq!(freed.reserved_bytes(), runtime.heap().bytes());
}

#[test]
fn options_reach_the_heap_and_the_stack() {
    let options = RuntimeOptions {
        min_heap: 8 << 20,
        growth: 3.0,
        stack_limit: 4096,
        ..RuntimeOptions::default()
    };
    let runtime = Runtime::new(options).unwrap();
    assert_eq!(runtime.heap().gc().min_heap, 8 << 20);
    assert_eq!(runtime.heap().gc().growth_factor, 3.0);
    // The budget is the minimum; the threshold leaves room for what is live
    // (all of the budget before the first collection).
    let report = runtime.memory_report();
    assert_eq!(report.budget, 8 << 20);
    assert_eq!(report.threshold, (8 << 20) - report.gc.live_bytes);
    assert_eq!(RuntimeOptions::default().stack_limit, 1 << 20);
}
