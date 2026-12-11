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
    let constructor = Value::object(
        runtime
            .ensure_intrinsic(oxide_core::Intrinsic::RegExp)
            .unwrap(),
    );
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

#[test]
fn static_array_buffer_is_zero_copy_and_immutable() {
    static ROM: [u8; 64 * 1024] = [0x5Au8; 64 * 1024];

    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    // Warm up the lazy Buffer intrinsic group before measuring the static buffer delta.
    let ab_proto = runtime
        .ensure_intrinsic(oxide_core::Intrinsic::ArrayBufferPrototype)
        .unwrap();
    let before = runtime.memory_report().reserved_bytes();

    let (buf, handle) = runtime.scope(|s| {
        let rooted = s.new_static_array_buffer(&ROM).unwrap();
        // Force a collection inside the RootScope to verify `Rooted<ObjectId>` keeps `buf` live.
        s.cx().run_gc();
        let h = s.hold(rooted.into());
        (rooted.get(), h)
    });

    // The 64 KiB static backing slice must not be billed as heap payload bytes.
    let after = runtime.memory_report().reserved_bytes();
    assert!(
        after.saturating_sub(before) < 4096,
        "static ArrayBuffer billed {} bytes",
        after.saturating_sub(before)
    );

    assert_eq!(runtime.array_buffer_len(buf), Some(ROM.len()));
    assert_eq!(
        runtime.array_buffer_bytes(buf).map(<[u8]>::len),
        Some(ROM.len())
    );
    {
        let mut cx = runtime.native_cx();
        let mut out = [0u8; 4];
        cx.array_buffer_read(buf, 1024, &mut out).unwrap();
        assert_eq!(out, [0x5A; 4]);
    }
    assert!(
        runtime
            .native_cx()
            .array_buffer_write(buf, 0, &[1, 2, 3, 4])
            .is_err(),
        "writing to a static ArrayBuffer must fail"
    );

    // Construct a DataView over the static buffer and inspect it via Runtime::data_view_view().
    let global = runtime.global_object();
    let dv_ctor = runtime.get_str(global, "DataView").unwrap();
    let dv_val = runtime
        .construct(
            dv_ctor,
            &[Value::object(buf), Value::number(16.0), Value::number(32.0)],
            dv_ctor,
        )
        .unwrap();
    let dv_obj = dv_val.as_object().unwrap();
    let dv_handle = runtime.hold(dv_val);
    assert_eq!(runtime.data_view_view(dv_obj), Some((buf, 16, Some(32))));

    // Verify transfer() and DataView.prototype.setUint8() reject the immutable buffer.
    let transfer_key = runtime.heap_mut().property_key("transfer").unwrap();
    let transfer_fn = runtime
        .get(ab_proto, transfer_key, Value::object(ab_proto))
        .unwrap();
    assert!(
        runtime.call(transfer_fn, Value::object(buf), &[]).is_err(),
        "ArrayBuffer.prototype.transfer must reject static buffers"
    );

    let dv_proto = runtime
        .ensure_intrinsic(oxide_core::Intrinsic::DataViewPrototype)
        .unwrap();
    let set_u8_key = runtime.heap_mut().property_key("setUint8").unwrap();
    let set_u8_fn = runtime
        .get(dv_proto, set_u8_key, Value::object(dv_proto))
        .unwrap();
    assert!(
        runtime
            .call(
                set_u8_fn,
                Value::object(dv_obj),
                &[Value::number(0.0), Value::number(7.0)],
            )
            .is_err(),
        "DataView.prototype.setUint8 must reject static buffers"
    );

    // Verify Uint8Array views can read while element and bulk mutations reject.
    let u8_name = runtime.heap_mut().property_key("Uint8Array").unwrap();
    let u8_ctor = runtime.get(global, u8_name, Value::object(global)).unwrap();
    let u8_val = runtime
        .construct(
            u8_ctor,
            &[Value::object(buf), Value::number(0.0), Value::number(8.0)],
            u8_ctor,
        )
        .unwrap();
    let u8_obj = u8_val.as_object().unwrap();
    let u8_handle = runtime.hold(u8_val);
    let idx0 = oxide_core::PropertyKey::index(0).unwrap();
    assert_eq!(
        runtime.get(u8_obj, idx0, Value::object(u8_obj)).unwrap(),
        Value::int32(0x5A)
    );
    assert!(
        runtime
            .set(u8_obj, idx0, Value::int32(1), Value::object(u8_obj))
            .is_err(),
        "Uint8Array element write must reject static buffers"
    );
    for method in ["fill", "reverse", "copyWithin"] {
        let key = runtime.heap_mut().property_key(method).unwrap();
        let func = runtime.get(u8_obj, key, Value::object(u8_obj)).unwrap();
        let args: &[Value] = match method {
            "fill" => &[Value::int32(1)],
            "copyWithin" => &[Value::int32(0), Value::int32(1)],
            _ => &[],
        };
        assert!(
            runtime.call(func, Value::object(u8_obj), args).is_err(),
            "Uint8Array.prototype.{method} must reject static buffers"
        );
    }

    runtime.release(u8_handle);
    runtime.release(dv_handle);
    runtime.release(handle);
}
