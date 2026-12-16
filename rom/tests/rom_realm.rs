//! Core-level tests for the build-time generated Flash/ROM-resident initial
//! JavaScript Realm (`oxide_rom::REALM`), verifying zero-RAM boot, structural
//! parity with cold initialization, Copy-on-Write isolation, and GC soundness.

use oxide_core::{
    HeapLimits, Intrinsic, ObjectKind, PropertyFlags, Runtime, RuntimeOptions, Value,
};

#[test]
fn boot_uses_zero_heap_ram() {
    let mut rt = oxide_rom::new_runtime(RuntimeOptions::default()).unwrap();
    let report = rt.memory_report();
    assert!(
        report.rom_bytes > 0 && report.rom_bytes < 160 * 1024,
        "unexpected ROM footprint: {} bytes",
        report.rom_bytes
    );
    assert_eq!(report.rom_cow_objects, 0);
    assert_eq!(
        report.reserved_bytes(),
        0,
        "fresh ROM runtime must reserve 0 bytes of dynamic heap RAM"
    );
    assert_eq!(rt.heap().bytes(), 0);

    // Running GC on a fresh ROM runtime must keep RAM at 0 bytes.
    rt.run_gc();
    let after_gc = rt.memory_report();
    assert_eq!(after_gc.reserved_bytes(), 0);
    assert_eq!(after_gc.rom_cow_objects, 0);
    assert_eq!(after_gc.objects.live, oxide_rom::REALM.objects.len());
}

#[test]
fn rom_matches_cold_realm_structure() {
    let cold = Runtime::new(RuntimeOptions::default()).unwrap();
    let rom = oxide_rom::new_runtime(RuntimeOptions::default()).unwrap();

    // Global own keys must match in exact order (QuickJS GLOBAL_ORDER).
    let cold_keys: Vec<String> = cold
        .heap()
        .own_keys(cold.realm().global())
        .into_iter()
        .map(|k| format!("{k:?}"))
        .collect();
    let rom_keys: Vec<String> = rom
        .heap()
        .own_keys(rom.realm().global())
        .into_iter()
        .map(|k| format!("{k:?}"))
        .collect();
    assert_eq!(cold_keys.len(), rom_keys.len());

    // Compare property names by actual string/symbol text on global and key prototypes.
    let key_names = |rt: &Runtime, obj| -> Vec<String> {
        rt.heap()
            .own_keys(obj)
            .into_iter()
            .map(|k| match k.kind() {
                oxide_core::KeyKind::Index(i) => i.to_string(),
                oxide_core::KeyKind::String(id) => rt.heap().string_text(id),
                oxide_core::KeyKind::Symbol(id) => rt
                    .heap()
                    .symbol_description(id)
                    .map_or_else(|| "Symbol()".into(), |d| rt.heap().string_text(d)),
            })
            .collect()
    };

    assert_eq!(
        key_names(&cold, cold.realm().global()),
        key_names(&rom, rom.realm().global())
    );
    for &intrinsic in &[
        Intrinsic::ObjectPrototype,
        Intrinsic::FunctionPrototype,
        Intrinsic::ArrayPrototype,
        Intrinsic::StringPrototype,
        Intrinsic::NumberPrototype,
        Intrinsic::BooleanPrototype,
        Intrinsic::RegExpPrototype,
        Intrinsic::ErrorPrototype,
        Intrinsic::PromisePrototype,
        Intrinsic::MapPrototype,
        Intrinsic::SetPrototype,
        Intrinsic::TypedArrayPrototype,
        Intrinsic::Object,
        Intrinsic::Array,
        Intrinsic::String,
        Intrinsic::Number,
    ] {
        assert_eq!(
            key_names(&cold, cold.realm().intrinsic(intrinsic)),
            key_names(&rom, rom.realm().intrinsic(intrinsic)),
            "mismatch on {intrinsic:?}"
        );
    }

    // Internal slots on Number.prototype and Boolean.prototype match.
    assert_eq!(
        rom.heap()
            .internal_slot(rom.realm().intrinsic(Intrinsic::NumberPrototype), 0),
        Value::int32(0)
    );
    assert_eq!(
        rom.heap()
            .internal_slot(rom.realm().intrinsic(Intrinsic::BooleanPrototype), 0),
        Value::FALSE
    );

    // Reading everything above must not have triggered any CoW.
    assert_eq!(rom.memory_report().rom_cow_objects, 0);
    assert_eq!(rom.memory_report().reserved_bytes(), 0);
}

#[test]
fn cow_mutates_only_touched_rom_objects_and_gc_traces_them() {
    let mut rt = oxide_rom::new_runtime(RuntimeOptions::default()).unwrap();
    let global = rt.realm().global();
    let obj_proto = rt.realm().intrinsic(Intrinsic::ObjectPrototype);

    // Interning an existing ROM atom allocates zero RAM.
    let before_bytes = rt.heap().bytes();
    let length_key = rt.heap_mut().property_key("length").unwrap();
    assert_eq!(rt.heap().bytes(), before_bytes);

    // Allocate a RAM object and store it on globalThis (triggers CoW on globalThis only).
    let ram_obj = rt
        .heap_mut()
        .alloc_object(ObjectKind::Ordinary, Some(obj_proto), 4)
        .unwrap();
    let handle = rt.hold(Value::object(ram_obj));
    rt.heap_mut()
        .add_property(
            ram_obj,
            length_key,
            PropertyFlags::DEFAULT,
            Value::int32(77),
        )
        .unwrap();
    let k = rt.heap_mut().property_key_pinned("customRamObj").unwrap();
    rt.heap_mut()
        .add_property(global, k, PropertyFlags::DEFAULT, Value::object(ram_obj))
        .unwrap();
    rt.release(handle);

    // Only globalThis should have been CoW'd among the 600+ ROM objects.
    assert_eq!(rt.memory_report().rom_cow_objects, 1);

    // GC must keep ram_obj alive because mutated globalThis references it.
    rt.run_gc();
    let loaded = rt.heap().get_property(global, k).unwrap();
    assert_eq!(loaded, Value::object(ram_obj));
    assert_eq!(
        rt.heap().get_property(ram_obj, length_key),
        Some(Value::int32(77))
    );

    // Delete the property from globalThis and collect: ram_obj must be swept!
    assert!(rt.heap_mut().delete_property(global, k).unwrap());
    rt.run_gc();
    assert_eq!(rt.heap().get_property(global, k), None);
    assert!(!rt.heap().is_live(Value::object(ram_obj)));
}

#[test]
fn cow_prototype_reparent_does_not_cycle_on_invalidation() {
    let mut rt = oxide_rom::new_runtime(RuntimeOptions::default()).unwrap();
    let obj_proto = rt.realm().intrinsic(Intrinsic::ObjectPrototype);
    let err_proto = rt.realm().intrinsic(Intrinsic::ErrorPrototype);

    // Initially Error.prototype inherits from Object.prototype (in ROM).
    assert_eq!(rt.heap().prototype_of(err_proto), Some(obj_proto));

    // Detach Error.prototype, then reparent Object.prototype -> Error.prototype.
    rt.heap_mut().set_prototype(err_proto, None).unwrap();
    rt.heap_mut()
        .set_prototype(obj_proto, Some(err_proto))
        .unwrap();

    // Request validity cells, then mutate both prototypes: must invalidate
    // cleanly without looping infinitely!
    let c1 = rt.heap_mut().chain_cell(obj_proto).unwrap();
    let c2 = rt.heap_mut().chain_cell(err_proto).unwrap();
    assert!(rt.heap().cell_is_valid(c1));
    assert!(rt.heap().cell_is_valid(c2));

    let k = rt.heap_mut().property_key("reparented").unwrap();
    rt.heap_mut()
        .add_property(err_proto, k, PropertyFlags::DEFAULT, Value::int32(1))
        .unwrap();
    assert!(!rt.heap().cell_is_valid(c1));
    assert!(!rt.heap().cell_is_valid(c2));
    rt.run_gc();
}

#[test]
fn multiple_runtimes_share_rom_with_full_isolation() {
    let mut rt1 = oxide_rom::new_runtime(RuntimeOptions::default()).unwrap();
    let mut rt2 = oxide_rom::new_runtime(RuntimeOptions::default()).unwrap();

    let key = rt1.heap_mut().property_key("isolatedProp").unwrap();
    let obj_proto1 = rt1.realm().intrinsic(Intrinsic::ObjectPrototype);
    rt1.heap_mut()
        .add_property(obj_proto1, key, PropertyFlags::DEFAULT, Value::int32(999))
        .unwrap();

    let key2 = rt2.heap_mut().property_key("isolatedProp").unwrap();
    let obj_proto2 = rt2.realm().intrinsic(Intrinsic::ObjectPrototype);
    assert_eq!(rt2.heap().get_property(obj_proto2, key2), None);
    assert_eq!(rt2.memory_report().rom_cow_objects, 0);
    assert_eq!(rt1.memory_report().rom_cow_objects, 1);
}

#[test]
fn rom_boots_under_tiny_heap_cap() {
    // Cold init requires >200 KiB; a ROM realm boots cleanly under a 16 KiB RAM cap!
    let tiny = RuntimeOptions {
        heap: HeapLimits {
            max_bytes: 16 * 1024,
        },
        min_heap: 4 * 1024,
        ..RuntimeOptions::default()
    };
    let mut rt = oxide_rom::new_runtime(tiny).unwrap();
    assert_eq!(rt.heap().bytes(), 0);

    // Preallocated OOM error lives in ROM and is readable under the tiny cap.
    let oom = rt.realm().intrinsic(Intrinsic::OutOfMemoryError);
    let msg_key = rt.heap_mut().property_key("message").unwrap();
    let msg = rt.heap().get_property(oom, msg_key).unwrap();
    assert_eq!(
        rt.heap().string_text(msg.as_string().unwrap()),
        "out of memory"
    );
}
