//! The memory report reads the heap without a collection, its reserved total is
//! what the cap compares against, and its live counts follow a known object
//! graph exactly. Passes under `--features gc-stress`.

use oxide_core::{Runtime, RuntimeOptions, Value};

#[test]
fn the_report_matches_the_heap_and_a_known_graph() {
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    runtime.run_gc();
    let before = runtime.memory_report();
    assert_eq!(before.reserved_bytes(), runtime.heap().bytes());
    assert_eq!(before.atom_capacity, runtime.heap().atom_table().capacity());
    assert_eq!(before.atom_bytes, runtime.heap().atom_table().bytes());
    assert!(before.atom_bytes <= before.table_bytes);
    assert!(before.shapes.extra_bytes > 0);
    assert!(before.internals.extra_bytes > 0);
    assert!(before.gc_workspace_bytes > 0);
    assert!(before.vm_stack_bytes > 0);
    assert!(before.roots_and_jobs_bytes > 0);
    let mut handles = Vec::new();
    for _ in 0..500 {
        let object = runtime.new_object().unwrap();
        handles.push(runtime.hold(Value::object(object)));
    }
    let array = runtime.new_array(8).unwrap();
    handles.push(runtime.hold(Value::object(array)));
    let report = runtime.memory_report();
    assert!(report.roots_and_jobs_bytes > before.roots_and_jobs_bytes);
    assert!(report.to_string().contains("outside heap cap:"));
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
    assert!(report.code.regexp_reserved_bytes > report.code.regexp_bytes);
    assert_eq!(report.reserved_bytes(), runtime.heap().bytes());
    runtime.release(handle);
    runtime.run_gc();
    let freed = runtime.memory_report();
    assert_eq!(freed.code.regexp_programs, 0);
    assert_eq!(freed.code.regexp_bytes, 0);
    assert!(freed.code.regexp_reserved_bytes < report.code.regexp_reserved_bytes);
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
fn low_memory_returns_free_tails_but_keeps_interior_slots_reusable() {
    let mut rt = Runtime::with_config(oxide_core::RuntimeConfig::low_memory()).unwrap();
    let mut roots = Vec::new();
    for _ in 0..1024 {
        let array = rt.new_array(16).unwrap();
        roots.push(rt.hold(Value::object(array)));
    }
    rt.run_gc();
    let full = rt.memory_report();

    // One live array keeps the holes in both vectors away from the end.
    let last = roots.pop().unwrap();
    for handle in roots.drain(512..) {
        rt.release(handle);
    }
    rt.run_gc();
    #[cfg(feature = "gc-stress")]
    rt.run_gc(); // Make the interior slots reusable.
    let holes = rt.memory_report();
    assert_eq!(holes.objects.live, full.objects.live - 511);
    assert_eq!(holes.values.used_slots, full.values.used_slots - 511 * 16);
    assert_eq!(holes.objects.reserved_bytes, full.objects.reserved_bytes);
    assert_eq!(holes.values.reserved_bytes, full.values.reserved_bytes);

    // One more array fits in the holes without extending either vector.
    rt.new_array(16).unwrap();
    let reused = rt.memory_report();
    assert_eq!(reused.objects.capacity, full.objects.capacity);
    assert_eq!(reused.values.capacity_slots, full.values.capacity_slots);

    rt.release(last);
    rt.run_gc();
    #[cfg(feature = "gc-stress")]
    rt.run_gc(); // Release the last record from quarantine.
    let trimmed = rt.memory_report();
    assert_eq!(trimmed.objects.live, full.objects.live - 512);
    assert_eq!(trimmed.values.used_slots, full.values.used_slots - 512 * 16);
    assert!(trimmed.objects.reserved_bytes < full.objects.reserved_bytes * 3 / 4);
    assert!(trimmed.values.reserved_bytes < full.values.reserved_bytes * 3 / 4);
    assert_eq!(trimmed.reserved_bytes(), rt.heap().bytes());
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
fn a_static_buffer_charges_one_copy_and_releases_it_on_gc_or_detach() {
    use oxide_core::{Intrinsic, RuntimeConfig, Throw};

    static BYTES: [u8; 64 << 10] = [17; 64 << 10];
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    rt.run_gc();
    let initial = rt.memory_report().internals.used_bytes;
    let a = rt.new_static_array_buffer(&BYTES).unwrap();
    let a_root = rt.hold(Value::object(a));
    let b = rt.native_cx().new_static_array_buffer(&BYTES).unwrap();
    let b_root = rt.hold(Value::object(b));
    rt.run_gc();

    let borrowed = rt.memory_report();
    let cap = borrowed.reserved_bytes() + BYTES.len();
    rt.heap_mut().gc_mut().limits.max_bytes = cap;
    assert!(borrowed.internals.used_bytes - initial < 1024);
    assert!(core::ptr::eq(
        rt.native_cx().array_buffer_bytes(a).unwrap(),
        &BYTES[..]
    ));
    rt.native_cx().array_buffer_write(a, 123, &[42]).unwrap();
    rt.native_cx().array_buffer_write(a, 124, &[43]).unwrap();
    let copied = rt.memory_report();
    assert_eq!(copied.reserved_bytes(), cap);
    assert_eq!(copied.reserved_bytes(), rt.heap().bytes());
    assert_eq!(
        copied.internals.used_bytes - borrowed.internals.used_bytes,
        BYTES.len()
    );

    // A second copy does not fit. Collection must keep both the existing
    // private copy and the original backing of the failed write alive.
    let oom = Throw(Value::object(rt.intrinsic(Intrinsic::OutOfMemoryError)));
    for _ in 0..100 {
        assert_eq!(rt.native_cx().array_buffer_write(b, 0, &[5]), Err(oom));
    }
    assert_eq!(
        &rt.native_cx().array_buffer_bytes(a).unwrap()[123..125],
        &[42, 43]
    );
    assert!(core::ptr::eq(
        rt.native_cx().array_buffer_bytes(b).unwrap(),
        &BYTES[..]
    ));
    rt.detach_array_buffer(Value::object(a)).unwrap();
    assert_eq!(rt.native_cx().array_buffer_bytes(a), None);
    assert_eq!(
        rt.memory_report().internals.used_bytes,
        borrowed.internals.used_bytes
    );
    rt.native_cx().array_buffer_write(b, 0, &[5]).unwrap();
    assert_eq!(rt.native_cx().array_buffer_bytes(b).unwrap()[0], 5);
    assert_eq!(BYTES[0], 17);

    rt.release(a_root);
    rt.release(b_root);
    rt.run_gc();
    assert_eq!(rt.memory_report().internals.used_bytes, initial);
    assert_eq!(rt.memory_report().reserved_bytes(), rt.heap().bytes());
}

#[test]
fn the_heap_cap_counts_owned_buffers_across_allocations() {
    use oxide_core::{Intrinsic, Throw};

    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    let len = 64 << 10;
    let first = rt.native_cx().new_array_buffer(len).unwrap();
    let root = rt.hold(Value::object(first));
    rt.run_gc();
    let cap = rt.heap().bytes() + 4096;
    rt.heap_mut().gc_mut().limits.max_bytes = cap;
    let oom = Throw(Value::object(rt.intrinsic(Intrinsic::OutOfMemoryError)));
    assert_eq!(rt.native_cx().new_array_buffer(len), Err(oom));
    rt.release(root);
    let next = rt.native_cx().new_array_buffer(len).unwrap();
    assert_eq!(rt.native_cx().array_buffer_len(next), Some(len));
    assert!(rt.heap().bytes() <= cap);
}

#[test]
fn a_buffer_copy_counts_toward_the_cap_without_expanding_the_gc_trigger() {
    // A long-lived payload does not provide reusable slots for new objects.
    static ASSET: [u8; 1 << 20] = [1; 1 << 20];
    for config in [
        oxide_core::RuntimeConfig::default(),
        oxide_core::RuntimeConfig::low_memory(),
    ] {
        let mut rt = Runtime::with_config(config).unwrap();
        let buffer = rt.new_static_array_buffer(&ASSET).unwrap();
        let root = rt.hold(Value::object(buffer));
        rt.run_gc();
        let before = rt.memory_report();

        rt.native_cx().array_buffer_write(buffer, 0, &[2]).unwrap();
        rt.run_gc();
        let after = rt.memory_report();
        assert_eq!(after.gc.live_bytes, before.gc.live_bytes + ASSET.len());
        assert_eq!(
            after.reserved_bytes(),
            before.reserved_bytes() + ASSET.len()
        );
        assert_eq!(after.threshold, before.threshold);
        assert_eq!(after.budget, before.budget + ASSET.len());
        rt.release(root);
    }
}
