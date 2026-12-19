//! The memory report reads the heap without a collection, its reserved total is
//! what the cap compares against, and its live counts follow a known object
//! graph exactly. Passes under `--features gc-stress`.

use oxide_core::{Heap, ObjectKind, PropertyFlags, PropertyKey, Runtime, RuntimeOptions, Value};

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
fn low_memory_is_opt_in_and_preserves_host_limits() {
    use oxide_core::RuntimeConfig;
    let normal = Runtime::new(RuntimeOptions::default()).unwrap();
    let configured = Runtime::with_config(RuntimeConfig::default()).unwrap();
    assert_eq!(normal.heap().bytes(), configured.heap().bytes());
    assert_eq!(normal.heap().gc().min_heap, 1 << 20);
    assert_eq!(normal.heap().gc().growth_factor, 2.0);

    let mut config = RuntimeConfig::low_memory();
    config.options.heap.max_bytes = 160 << 10;
    let mut runtime = Runtime::with_config(config).unwrap();
    assert_eq!(runtime.heap().gc().min_heap, 128 << 10);
    assert_eq!(runtime.heap().gc().growth_factor, 0.5);
    assert_eq!(runtime.memory_report().cap, 160 << 10);
    assert!(runtime.heap().bytes() < normal.heap().bytes());
    runtime.run_gc();
    let object = runtime.new_object().unwrap();
    assert!(runtime.heap().is_live(Value::object(object)));
    assert!(runtime.heap().bytes() <= 160 << 10);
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

#[test]
fn shared_shape_lookup_table_is_charged_once_until_the_last_owner_dies() {
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let mut make = || {
        let obj = runtime
            .heap_mut()
            .alloc_object(ObjectKind::Ordinary, None, 9)
            .unwrap();
        let hold = runtime.hold(Value::object(obj));
        for i in 0..9 {
            runtime
                .heap_mut()
                .add_property(
                    obj,
                    PropertyKey::index(i).unwrap(),
                    PropertyFlags::DEFAULT,
                    Value::TRUE,
                )
                .unwrap();
        }
        (obj, hold)
    };
    let (a, hold_a) = make();
    let (b, hold_b) = make();
    runtime.run_gc();
    let heap = runtime.heap();
    let shape = heap.shape_of(a);
    assert_eq!(shape, heap.shape_of(b));
    let before = runtime.memory_report();
    let key = PropertyKey::index(7).unwrap();
    assert_eq!(heap.lookup_own(a, key), Some((7, PropertyFlags::DEFAULT)));
    let table = heap.shape(shape).table.get().unwrap();
    let bytes = size_of_val(table.as_ref()) + table.allocation_size();
    assert_eq!(heap.bytes(), before.reserved_bytes() + bytes);
    assert_eq!(heap.lookup_own(b, key), Some((7, PropertyFlags::DEFAULT)));
    let after = runtime.memory_report();
    assert_eq!(after.table_bytes, before.table_bytes + bytes);
    assert_eq!(after.reserved_bytes(), heap.bytes());

    // A lookup builds a side table. It must not change the live records
    // used to decide how much to allocate before the next collection.
    runtime.run_gc();
    let cached = runtime.memory_report();
    assert_eq!(cached.threshold, before.threshold);
    assert_eq!(cached.gc.live_bytes, before.gc.live_bytes);
    assert_eq!(runtime.heap().used_bytes(), before.gc.live_bytes);
    assert_eq!(cached.table_bytes, after.table_bytes);

    runtime.release(hold_a);
    runtime.run_gc();
    assert_eq!(runtime.memory_report().table_bytes, after.table_bytes);
    runtime.release(hold_b);
    runtime.run_gc();
    let freed = runtime.memory_report();
    assert_eq!(freed.table_bytes, before.table_bytes);
    assert_eq!(freed.reserved_bytes(), runtime.heap().bytes());
}

#[test]
fn embedded_writes_leave_room_for_the_final_lookup_table() {
    use oxide_core::{PropertyDescriptor, RuntimeConfig, shape::DICTIONARY_THRESHOLD};

    for define in [true, false] {
        let mut config = RuntimeConfig::low_memory();
        config.options.heap.max_bytes = 160 << 10;
        let mut runtime = Runtime::with_config(config).unwrap();
        let object = runtime.new_object().unwrap();
        let handle = runtime.hold(Value::object(object));
        let first = runtime.heap_mut().property_key_pinned("p0").unwrap();
        for i in 0..DICTIONARY_THRESHOLD {
            let key = runtime
                .heap_mut()
                .property_key_pinned(&format!("p{i}"))
                .unwrap();
            let parent = runtime.heap().shape_of(object);
            let value = Value::int32(i as i32);
            let added = if define {
                let data = PropertyDescriptor {
                    value: Some(value),
                    writable: Some(true),
                    enumerable: Some(true),
                    configurable: Some(true),
                    ..Default::default()
                };
                runtime.define_own_property(object, key, &data)
            } else {
                runtime.set(object, key, value, Value::object(object))
            };
            assert!(added.unwrap());
            assert!(
                !runtime.heap().shape(parent).has_table(),
                "define={define}, {i} keys"
            );
        }
        runtime.run_gc();
        let full = runtime.heap().shape_of(object);
        assert!(!runtime.heap().shape(full).has_table());
        assert_eq!(
            runtime.get(object, first, Value::object(object)).unwrap(),
            Value::int32(0)
        );
        assert!(runtime.heap().shape(full).has_table());
        assert!(runtime.heap().bytes() <= 160 << 10);
        runtime.release(handle);
    }
}

#[test]
fn a_missing_descriptor_read_can_index_the_finished_shape() {
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let object = runtime.new_object().unwrap();
    let handle = runtime.hold(Value::object(object));
    for i in 0..=oxide_core::shape::TABLE_THRESHOLD {
        let key = runtime
            .heap_mut()
            .property_key_pinned(&format!("p{i}"))
            .unwrap();
        runtime
            .heap_mut()
            .add_property(object, key, PropertyFlags::DEFAULT, Value::TRUE)
            .unwrap();
    }
    let id = runtime.heap().shape_of(object);
    let absent = runtime.heap_mut().property_key_pinned("absent").unwrap();
    assert!(!runtime.heap().shape(id).has_table());
    let before = runtime.heap().bytes();
    assert_eq!(runtime.get_own_property(object, absent).unwrap(), None);
    assert!(runtime.heap().shape(id).has_table());
    let after = runtime.heap().bytes();
    assert!(after > before);
    assert_eq!(runtime.get_own_property(object, absent).unwrap(), None);
    assert_eq!(runtime.heap().bytes(), after);
    runtime.release(handle);
}

#[test]
fn lookup_at_the_cap_needs_no_cache_and_can_cache_later() {
    use oxide_core::shape::{DICTIONARY_THRESHOLD, TABLE_THRESHOLD};

    let mut heap = Heap::default();
    let obj = heap.alloc_object(ObjectKind::Ordinary, None, 9).unwrap();
    heap.handles().create(Value::object(obj));
    let key = PropertyKey::index(0).unwrap();
    let missing = PropertyKey::index(100).unwrap();
    // Exercise every bucket-size transition up to dictionary mode.
    for count in 1..=DICTIONARY_THRESHOLD {
        let name = PropertyKey::index(count - 1).unwrap();
        heap.add_property(obj, name, PropertyFlags::DEFAULT, Value::TRUE)
            .unwrap();
        if count <= TABLE_THRESHOLD {
            continue;
        }
        let before = heap.bytes();
        let shape = heap.shape_of(obj);
        heap.gc_mut().limits.max_bytes = before;
        assert_eq!(heap.lookup_own(obj, key), Some((0, PropertyFlags::DEFAULT)));
        assert_eq!(heap.lookup_own(obj, missing), None);
        assert!(!heap.shape(shape).has_table());
        assert_eq!(heap.bytes(), before);

        heap.gc_mut().limits.max_bytes = before + 4096;
        assert_eq!(heap.lookup_own(obj, key), Some((0, PropertyFlags::DEFAULT)));
        assert!(heap.shape(shape).has_table());
        assert!((before + 1..=before + 4096).contains(&heap.bytes()));
        heap.gc_mut().limits.max_bytes = usize::MAX;
    }
}
