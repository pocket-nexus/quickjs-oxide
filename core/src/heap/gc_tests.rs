use alloc::boxed::Box;

use super::super::object::InternalData;
use super::super::table::Table;
use super::*;

#[test]
fn symbol_keeps_an_unflattened_rope_description_and_its_halves() {
    let mut heap = Heap::default();
    let left = heap.alloc_string("left").unwrap();
    heap.roots().push(Value::string(left));
    let right = heap.alloc_string("right").unwrap();
    heap.roots().push(Value::string(right));
    let rope = heap.alloc_rope(left, right).unwrap();
    heap.roots().push(Value::string(rope));
    let symbol = heap.alloc_symbol(Some(rope), false).unwrap();

    // Only the Symbol remains rooted; its unflattened description owns both halves.
    heap.roots().truncate(RootMark(0));
    heap.roots().push(Value::symbol(symbol));
    assert!(heap.strings.get(rope.index()).flat().is_none());
    heap.collect();

    assert_eq!(
        (
            heap.is_live(Value::string(left)),
            heap.is_live(Value::string(right)),
        ),
        (true, true),
        "a live Symbol's rope description must retain both children"
    );
    assert_eq!(
        heap.string_text(heap.symbol_description(symbol).unwrap()),
        "leftright"
    );
}

#[test]
fn verification_does_not_root_a_dead_weak_map_in_the_next_collection() {
    let mut heap = Heap::default();
    heap.set_gc_manual(true);
    let key = heap.alloc_scope(None, 0).unwrap().object();
    heap.roots().push(Value::object(key));
    let value = heap.alloc_scope(None, 0).unwrap().object();
    heap.roots().push(Value::object(value));
    let map = heap
        .alloc_internal(
            ObjectKind::Builtin,
            InternalTag::WeakMap,
            None,
            0,
            &[],
            InternalData::Table(Box::new(Table::new(2))),
            0,
        )
        .unwrap();
    heap.roots().push(Value::object(map));
    heap.table_set(map, Value::object(key), Value::object(value))
        .unwrap();
    heap.collect();
    heap.verify();
    heap.verify(); // Repeated diagnostics must not accumulate semantic roots.

    // Keep only the key rooted: the dead map must not keep its value alive.
    heap.roots.stack.truncate(RootMark(0));
    heap.roots().push(Value::object(key));
    heap.collect();
    assert!(heap.is_live(Value::object(key)));
    assert!(!heap.is_live(Value::object(map)));
    assert!(!heap.is_live(Value::object(value)));
}

#[test]
fn symbol_keeps_a_nested_rope_description_and_every_leaf() {
    let mut heap = Heap::default();
    let mut leaves = Vec::new();
    for text in ["a", "b", "c"] {
        let leaf = heap.alloc_string(text).unwrap();
        heap.roots().push(Value::string(leaf));
        leaves.push(leaf);
    }
    let inner = heap.alloc_rope(leaves[0], leaves[1]).unwrap();
    heap.roots().push(Value::string(inner));
    let outer = heap.alloc_rope(inner, leaves[2]).unwrap();
    heap.roots().push(Value::string(outer));
    let symbol = heap.alloc_symbol(Some(outer), false).unwrap();

    // Only the Symbol remains rooted; the leaves are two ropes below it.
    heap.roots().truncate(RootMark(0));
    heap.roots().push(Value::symbol(symbol));
    assert!(heap.strings.get(outer.index()).flat().is_none());
    assert!(heap.strings.get(inner.index()).flat().is_none());
    heap.collect();
    heap.verify();

    assert!(
        leaves.iter().all(|&leaf| heap.is_live(Value::string(leaf))),
        "a live Symbol's nested rope description must retain every leaf"
    );
    assert_eq!(
        heap.string_text(heap.symbol_description(symbol).unwrap()),
        "abc"
    );
}

#[test]
#[should_panic(expected = "(left half of rope")]
fn edge_check_reports_a_freed_rope_half() {
    let mut heap = Heap::default();
    let left = heap.alloc_string("left").unwrap();
    heap.roots().push(Value::string(left));
    let right = heap.alloc_string("right").unwrap();
    heap.roots().push(Value::string(right));
    let rope = heap.alloc_rope(left, right).unwrap();
    heap.roots().push(Value::string(rope));
    heap.collect();
    heap.verify_edges();

    heap.strings.free(left.index());
    heap.verify_edges();
}

#[test]
#[should_panic(expected = "(description of symbol")]
fn edge_check_reports_a_freed_symbol_description() {
    let mut heap = Heap::default();
    let description = heap.alloc_string("description").unwrap();
    heap.roots().push(Value::string(description));
    let symbol = heap.alloc_symbol(Some(description), false).unwrap();
    heap.roots().push(Value::symbol(symbol));
    heap.collect();
    heap.verify_edges();

    heap.strings.free(description.index());
    heap.verify_edges();
}

#[test]
#[should_panic(expected = "gc verify: frame 0 runs bytecode")]
fn edge_check_reports_a_frame_running_another_functions_bytecode() {
    let mut heap = Heap::default();
    let mut functions = Vec::new();
    for unit in 0..2 {
        let tree = [super::super::BytecodeTemplate {
            unit: crate::bytecode::CodeUnitId(unit),
            constants: &[],
            children: &[],
        }];
        let function = heap.alloc_bytecode_function(None, None, &tree).unwrap();
        heap.roots().push(Value::object(function));
        functions.push(function);
    }
    let bytecode =
        |heap: &Heap, function| crate::value::BytecodeId(heap.function_record(function).bytecode);
    let frame = |function, bytecode, unit| crate::vm::Frame {
        unit: crate::bytecode::CodeUnitId(unit),
        function,
        bytecode,
        base: 0,
        return_pc: 0,
        return_dst: 0,
        argc: 0,
        flags: 0,
    };
    let own = bytecode(&heap, functions[0]);
    heap.vm.frames.push(frame(functions[0], own, 0));
    heap.collect();
    heap.verify_edges();

    let other = bytecode(&heap, functions[1]);
    heap.vm.frames[0] = frame(functions[0], other, 1);
    heap.verify_edges();
}

fn manual_heap() -> Heap {
    let mut heap = Heap::default();
    heap.set_gc_manual(true);
    #[cfg(feature = "gc-stress")]
    {
        heap.gc.stress = false;
    }
    heap
}

#[test]
fn single_range_allocations_charge_the_rounded_size_and_keep_the_prototype() {
    use super::super::object::ObjectHeader;

    for (kind, named, elements) in [
        (ObjectKind::Ordinary, 0, 0),
        (ObjectKind::Ordinary, 5, 0),
        (ObjectKind::Array, 5, 0),
        (ObjectKind::Array, 0, 5),
    ] {
        for extra in [0, 1] {
            let mut heap = manual_heap();
            let prototype = heap.alloc_object(ObjectKind::Ordinary, None, 3).unwrap();
            let before = heap.gc.allocated;
            let bytes = size_of::<ObjectHeader>() + if named + elements == 0 { 0 } else { 48 };
            heap.gc.room = Room::new(usize::MAX, before + bytes + extra);
            let object = if elements == 0 {
                heap.alloc_object(kind, Some(prototype), named)
            } else {
                heap.alloc_array(Some(prototype), elements)
            }
            .unwrap();
            heap.roots().push(Value::object(object));
            let header = heap.header(object);
            assert_eq!(header.slots().len, if named == 0 { 0 } else { 6 });
            assert_eq!(header.elements().len, if elements == 0 { 0 } else { 6 });
            assert_eq!(heap.prototype_of(object), Some(prototype));
            assert_eq!(heap.header(prototype).slots().len, 3);
            assert_eq!(heap.gc.stats.collections, u64::from(extra == 0));
            assert_eq!(
                heap.gc.allocated,
                if extra == 0 { bytes } else { before + bytes }
            );
            heap.verify();
        }
    }
}

#[test]
fn single_range_allocations_refuse_impossible_lengths_before_charging() {
    let mut heap = manual_heap();
    let before = heap.bytes();
    for len in [u32::MAX, (1 << 31) + 1] {
        assert_eq!(
            heap.alloc_object(ObjectKind::Ordinary, None, len),
            Err(HeapError::OutOfMemory)
        );
        assert_eq!(heap.alloc_array(None, len), Err(HeapError::OutOfMemory));
    }
    assert_eq!(heap.bytes(), before);
    assert_eq!(heap.gc.allocated, 0);
}

#[test]
fn sweep_compacts_all_four_range_owners_after_a_spike() {
    use super::super::BytecodeTemplate;
    use crate::bytecode::CodeUnitId;
    use crate::shape::PropertyFlags;

    let mut heap = manual_heap();
    heap.gc.min_heap = 64 << 10;
    heap.alloc_array(None, 65_536).unwrap();
    let object = heap
        .alloc_object_with_elements(ObjectKind::Ordinary, None, 5, 9)
        .unwrap();
    let key = heap.property_key("v").unwrap();
    heap.add_property(object, key, PropertyFlags::DEFAULT, Value::int32(42))
        .unwrap();
    heap.set_element(object, 8, Value::int32(102)).unwrap();
    let function = heap
        .alloc_bytecode_function(
            None,
            None,
            &[
                BytecodeTemplate {
                    unit: CodeUnitId(0),
                    constants: &[Value::object(object)],
                    children: &[1],
                },
                BytecodeTemplate {
                    unit: CodeUnitId(1),
                    constants: &[Value::int32(12)],
                    children: &[],
                },
            ],
        )
        .unwrap();
    heap.roots().push(Value::object(function));
    let root = heap.function_bytecode(function).unwrap();
    let child = heap.bytecode_child(root, 0);
    let peak = heap.values.bytes();
    let live_slots = heap.values.total_slots() - 65_536;
    assert!(heap.header(object).slots().start >= 65_536);

    heap.collect();
    heap.verify();
    assert_eq!(heap.values.free_slots(), 0);
    assert_eq!(heap.values.total_slots(), live_slots);
    assert_eq!(heap.header(object).slots().start, 0);
    assert!(heap.values.bytes() < peak / 4);
    assert_eq!(heap.get_property(object, key), Some(Value::int32(42)));
    assert_eq!(heap.get_element(object, 8), Value::int32(102));
    assert_eq!(heap.function_bytecode(function), Some(root));
    assert_eq!(heap.bytecode_constant(root, 0), Value::object(object));
    assert_eq!(heap.bytecode_child(root, 0), child);
    assert_eq!(heap.bytecode_constant(child, 0), Value::int32(12));
}

#[test]
fn sweep_recycles_exact_classes_and_cuts_a_short_dead_tail() {
    let mut heap = manual_heap();
    let a = heap.alloc_object(ObjectKind::Ordinary, None, 3).unwrap();
    let first = heap.header(a).slots();
    heap.set_slot(a, 1, Value::TRUE);
    heap.alloc_object(ObjectKind::Ordinary, None, 3).unwrap();
    let live = heap.alloc_array(None, 128).unwrap();
    heap.roots().push(Value::object(live));
    heap.alloc_array(None, 1).unwrap();
    heap.collect();
    heap.verify();
    let slots = heap.header(live).elements();
    assert_eq!(
        heap.values.total_slots(),
        (slots.start + slots.len) as usize
    );
    if !cfg!(feature = "gc-stress") {
        assert_eq!(heap.values.free_slots(), 6);
        assert_eq!(heap.values.free_blocks().filter(|r| r.len == 3).count(), 2);
        let b = heap.alloc_object(ObjectKind::Ordinary, None, 3).unwrap();
        let recycled = heap.header(b).slots();
        assert_eq!(recycled, first);
        assert!(heap.values.slice(recycled).iter().all(|v| v.is_empty()));
    }
}

#[cfg(not(feature = "gc-stress"))]
#[test]
fn repeated_collection_keeps_a_reusable_budgeted_suffix() {
    let mut heap = manual_heap();
    heap.gc.min_heap = 1 << 20;
    let anchor = heap.alloc_array(None, 4).unwrap();
    heap.roots().push(Value::object(anchor));
    heap.alloc_array(None, 32_768).unwrap();
    heap.collect();
    assert_eq!(heap.values.free_slots(), 32_768);
    heap.collect();
    assert_eq!(heap.values.free_slots(), 32_768);
    heap.verify();
}

#[test]
fn tight_budgets_trim_dead_tails_even_without_fragmentation_compaction() {
    for capped in [true, false] {
        let mut heap = manual_heap();
        heap.gc.min_heap = 128 << 10;
        heap.gc.room.compact_growth = !capped;
        heap.alloc_array(None, 4096).unwrap();
        if capped {
            heap.gc.limits.max_bytes = heap.bytes();
        }
        heap.collect();
        assert_eq!(heap.values.total_slots(), 0);
        heap.verify();
    }
}

#[test]
fn sweep_compacts_stranded_cross_class_buckets() {
    let mut heap = manual_heap();
    for _ in 0..5000 {
        heap.alloc_object(ObjectKind::Ordinary, None, 4).unwrap();
    }
    let anchor = heap.alloc_array(None, 1).unwrap();
    heap.set_element(anchor, 0, Value::TRUE).unwrap();
    heap.roots().push(Value::object(anchor));
    heap.collect();
    #[cfg(not(feature = "gc-stress"))]
    assert_eq!(heap.values.free_slots(), 20_000);
    for i in 0..600 {
        let object = heap.alloc_array(None, 16).unwrap();
        heap.set_element(object, 15, Value::int32(i)).unwrap();
        heap.roots().push(Value::object(object));
    }
    heap.collect();
    heap.verify();
    assert_eq!(heap.values.free_slots(), 0);
    assert_eq!(heap.get_element(anchor, 0), Value::TRUE);
    for (i, value) in heap.roots.stack.values.iter().skip(1).enumerate() {
        assert_eq!(
            heap.get_element(value.as_object().unwrap(), 15),
            Value::int32(i as i32)
        );
    }
}

#[test]
fn recycling_a_long_dead_prefix_does_not_charge_the_heap_cap() {
    let mut heap = manual_heap();
    for _ in 0..4095 {
        heap.alloc_array(None, 1).unwrap();
    }
    let anchor = heap.alloc_array(None, 1).unwrap();
    heap.roots().push(Value::object(anchor));
    heap.set_element(anchor, 0, Value::TRUE).unwrap();
    heap.gc.limits.max_bytes = heap.bytes() + 1024;
    heap.collect();
    heap.verify();
    assert!(heap.bytes() <= heap.gc.limits.max_bytes);
    assert_eq!(heap.get_element(anchor, 0), Value::TRUE);
    heap.alloc_array(None, 1).unwrap();
    assert!(heap.bytes() <= heap.gc.limits.max_bytes);
}

#[test]
fn recycling_on_growth_does_not_allocate_a_side_list() {
    let mut heap = manual_heap();
    let array = heap.alloc_array(None, 1).unwrap();
    heap.gc.limits.max_bytes = heap.bytes() + 32;
    heap.set_element(array, 1, Value::TRUE).unwrap();
    assert!(heap.bytes() <= heap.gc.limits.max_bytes);
    assert_eq!(heap.get_element(array, 1), Value::TRUE);
}

#[test]
fn a_capped_rust_host_object_can_reuse_its_root_shape() {
    use crate::embed::host_object;
    use crate::shape::PropertyFlags;
    use alloc::rc::Rc;

    let mut heap = manual_heap();
    let first = host_object(&mut heap, None, Rc::new(1u32)).unwrap();
    for name in ["a", "b", "c"] {
        let key = heap.property_key(name).unwrap();
        heap.add_property(first, key, PropertyFlags::DEFAULT, Value::TRUE)
            .unwrap();
    }
    host_object(&mut heap, None, Rc::new(2u32)).unwrap();
    let anchor = host_object(&mut heap, None, Rc::new(3u32)).unwrap();
    heap.roots().push(Value::object(first));
    heap.roots().push(Value::object(anchor));
    heap.collect();
    heap.collect();
    assert_ne!(heap.shapes.growth_bytes(1), 0);
    let cap = heap.bytes();
    heap.gc.limits.max_bytes = cap;
    let new = host_object(&mut heap, None, Rc::new(42u32)).unwrap();
    heap.roots().push(Value::object(new));
    assert_eq!(heap.shape_of(new), heap.shape_of(anchor));
    let InternalData::HostData(data) = &heap.internal(new).data else {
        panic!("expected host data");
    };
    assert_eq!(data.downcast_ref::<u32>(), Some(&42));
    assert!(heap.bytes() <= cap);
    heap.verify();
}

#[test]
fn a_capped_object_uses_its_existing_root_shape_but_cannot_invent_one() {
    use crate::shape::PropertyFlags;

    for elements in [false, true] {
        let mut heap = manual_heap();
        let row = heap.alloc_object(ObjectKind::Ordinary, None, 7).unwrap();
        for name in ["a", "b", "c", "d", "e", "f", "g"] {
            let key = heap.property_key(name).unwrap();
            heap.add_property(row, key, PropertyFlags::DEFAULT, Value::TRUE)
                .unwrap();
        }
        heap.alloc_object(ObjectKind::Ordinary, None, 16).unwrap();
        let anchor = heap.alloc_object(ObjectKind::Ordinary, None, 8).unwrap();
        heap.roots().push(Value::object(row));
        heap.roots().push(Value::object(anchor));
        heap.collect();
        heap.collect();
        let root = heap.shape_of(anchor);
        assert_ne!(heap.shapes.growth_bytes(1), 0);
        assert_eq!(heap.objects.growth_bytes(1), 0);
        let cap = heap.bytes();
        heap.gc.limits.max_bytes = cap;
        assert_eq!(
            heap.alloc_object(ObjectKind::Ordinary, Some(anchor), 0),
            Err(HeapError::OutOfMemory)
        );
        heap.gc.room.threshold = 0;
        let new = if elements {
            heap.alloc_object_with_elements(ObjectKind::Ordinary, None, 5, 3)
        } else {
            heap.alloc_object(ObjectKind::Ordinary, None, 5)
        }
        .expect("the existing root needs no space in the shape arena");
        heap.roots().push(Value::object(new));
        assert_eq!(heap.shape_of(new), root);
        assert_eq!(heap.header(new).slots().len, 6);
        assert_eq!(
            heap.header(new).elements().len,
            if elements { 3 } else { 0 }
        );
        assert!(heap.bytes() <= cap);
        heap.verify();
    }
}

#[test]
fn a_full_compact_row_reuses_a_known_shape_at_the_heap_cap() {
    use crate::shape::PropertyFlags;

    for (collect, keep_target) in [(false, true), (true, true), (true, false)] {
        let mut heap = manual_heap();
        let first = heap.alloc_object(ObjectKind::Ordinary, None, 7).unwrap();
        let row = heap.alloc_object(ObjectKind::Ordinary, None, 6).unwrap();
        for name in ["a", "b", "c", "d", "e", "f"] {
            let key = heap.property_key(name).unwrap();
            for object in [first, row] {
                heap.add_property(object, key, PropertyFlags::DEFAULT, Value::TRUE)
                    .unwrap();
            }
        }
        let key = heap.property_key("g").unwrap();
        heap.add_property(first, key, PropertyFlags::DEFAULT, Value::FALSE)
            .unwrap();
        let target = heap.shape_of(first);
        // Keep all eight shapes, but leave enough room to grow the row.
        heap.alloc_object(ObjectKind::Ordinary, None, 8).unwrap();
        let anchor = heap.alloc_object(ObjectKind::Ordinary, None, 8).unwrap();
        for object in [anchor, row, first] {
            heap.roots().push(Value::object(object));
        }
        heap.collect();
        heap.collect();
        assert_eq!(heap.header(row).slots().len, 6);
        assert_eq!(heap.values.growth_bytes(8), 0);
        assert_ne!(heap.shapes.growth_bytes(1), 0);
        if !keep_target {
            heap.roots().pop_one();
        }
        let cap = heap.bytes();
        heap.gc.limits.max_bytes = cap;
        let before = heap.gc.stats.collections;
        if collect {
            heap.gc.room.threshold = 0;
        }
        heap.add_property(row, key, PropertyFlags::DEFAULT, Value::int32(42))
            .expect("a cached transition needs slots but no new shape");
        assert_eq!(heap.gc.stats.collections != before, collect);
        assert_eq!(heap.shape_of(row), target);
        assert_eq!(heap.header(row).slots().len, 8);
        assert_eq!(heap.get_property(row, key), Some(Value::int32(42)));
        assert!(heap.bytes() <= cap);
        heap.verify();
    }
}

#[test]
fn cached_arguments_fit_when_only_the_shape_arena_is_full() {
    use crate::shape::PropertyFlags;

    let mut heap = manual_heap();
    let proto = heap.alloc_object(ObjectKind::Ordinary, None, 0).unwrap();
    heap.roots().push(Value::object(proto));
    let first = heap
        .alloc_object_with_elements(ObjectKind::Arguments, Some(proto), 4, 0)
        .unwrap();
    heap.set_payload(first, NONE);
    heap.roots().push(Value::object(first));
    for name in ["length", "iterator", "callee"] {
        let key = heap.property_key(name).unwrap();
        heap.add_property(first, key, PropertyFlags::DEFAULT, Value::TRUE)
            .unwrap();
    }
    let shape = heap.shape_of(first);
    heap.arguments_shapes[0] = Some(shape);
    // Leave a hole large enough for both ranges and keep the shape arena
    // exactly full of reachable transitions.
    heap.alloc_object_with_elements(ObjectKind::Ordinary, None, 4, 5)
        .unwrap();
    let anchor = heap.alloc_object(ObjectKind::Ordinary, None, 8).unwrap();
    heap.roots().push(Value::object(anchor));
    for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
        if heap.shapes.growth_bytes(1) != 0 {
            break;
        }
        let key = heap.property_key(name).unwrap();
        heap.add_property(anchor, key, PropertyFlags::DEFAULT, Value::TRUE)
            .unwrap();
    }
    heap.collect();
    heap.collect();
    assert_ne!(heap.shapes.growth_bytes(1), 0);
    assert_eq!(heap.objects.growth_bytes(1), 0);
    let cap = heap.bytes();
    heap.gc.limits.max_bytes = cap;
    let initial = [
        Value::int32(5),
        Value::TRUE,
        Value::object(proto),
        Value::EMPTY,
    ];
    let object = heap
        .alloc_cached_arguments(shape, initial, 5)
        .expect("reuse the rooted shape");
    heap.roots().push(Value::object(object));
    assert_eq!(heap.bytes(), cap);
    assert_eq!(heap.prototype_of(object), Some(proto));
    let header = heap.header(object);
    assert_eq!(header.kind, ObjectKind::Arguments);
    assert_eq!(header.payload, NONE);
    assert_eq!(header.elements().len, 6);
    assert_eq!(heap.values.slice(header.slots()), &initial);
    assert!(
        heap.values
            .slice(header.elements())
            .iter()
            .all(|v| v.is_empty())
    );
    heap.verify();
}

#[test]
fn capped_pair_uses_two_distinct_blocks_or_splits_one() {
    for ranges in [[128, 128], [256, 0]] {
        let mut heap = manual_heap();
        for len in ranges {
            heap.alloc_array(None, len).unwrap();
        }
        let anchor = heap.alloc_array(None, 256).unwrap();
        heap.roots().push(Value::object(anchor));
        heap.gc.limits.max_bytes = heap.bytes();
        heap.collect();
        heap.collect(); // Release the stress quarantine.
        heap.gc.limits.max_bytes = heap.bytes();
        let object = heap
            .alloc_object_with_elements(ObjectKind::Ordinary, None, 128, 128)
            .expect("room in two free ranges");
        heap.roots().push(Value::object(object));
        assert_eq!(heap.header(object).slots().len, 128);
        assert_eq!(heap.header(object).elements().len, 128);
        assert!(heap.bytes() <= heap.gc.limits.max_bytes);
        heap.verify();
    }
}

#[test]
fn cap_preflight_reuses_bytecode_ranges_in_allocation_order() {
    use super::super::BytecodeTemplate;
    use crate::bytecode::CodeUnitId;
    let mut heap = manual_heap();
    let first = [Value::TRUE; 48];
    let second = [Value::FALSE; 32];
    let tree = [
        BytecodeTemplate {
            unit: CodeUnitId(0),
            constants: &first,
            children: &[1],
        },
        BytecodeTemplate {
            unit: CodeUnitId(1),
            constants: &second,
            children: &[],
        },
    ];
    heap.alloc_bytecode_function(None, None, &tree).unwrap();
    let keeper = heap.alloc_bytecode_function(None, None, &tree).unwrap();
    heap.roots().push(Value::object(keeper));
    // Fill any trailing capacity, keeping all the arenas at their high marks.
    let anchor = heap.alloc_array(None, 64).unwrap();
    heap.roots().push(Value::object(anchor));
    heap.gc.limits.max_bytes = heap.bytes();
    heap.collect();
    heap.collect();
    heap.gc.limits.max_bytes = heap.bytes();
    let function = heap.alloc_bytecode_function(None, None, &tree).unwrap();
    heap.roots().push(Value::object(function));
    heap.verify();
    assert!(heap.bytes() <= heap.gc.limits.max_bytes);
}

#[test]
fn cap_includes_the_bitmaps_of_a_growing_arena() {
    let mut heap = manual_heap();
    let baseline = heap.bytes();
    let records = heap.symbols.growth_bytes(1);
    heap.gc.limits.max_bytes = baseline + records;
    assert_eq!(heap.alloc_symbol(None, true), Err(HeapError::OutOfMemory));
    assert_eq!(heap.bytes(), baseline);

    let predicted = heap.growth_bytes(&Need {
        symbols: 1,
        ..Need::default()
    });
    heap.gc.limits.max_bytes = baseline + predicted;
    heap.alloc_symbol(None, true).unwrap();
    assert_eq!(heap.bytes(), baseline + predicted);
}

fn capped_heap_with_arrays(lengths: &[u32]) -> Heap {
    let mut heap = manual_heap();
    for &len in lengths {
        let anchor = heap.alloc_array(None, len).unwrap();
        heap.roots().push(Value::object(anchor));
    }
    heap.gc.limits.max_bytes = heap.bytes();
    heap
}

#[test]
fn a_heap_cap_accounts_for_named_slots_and_elements_separately() {
    // Of 32 slots, twelve remain. Five named properties need six and
    // seven elements need eight, so the two ranges cannot both fit.
    let mut heap = capped_heap_with_arrays(&[16, 4]);
    assert_eq!(
        heap.alloc_object_with_elements(ObjectKind::Ordinary, None, 5, 7),
        Err(HeapError::OutOfMemory)
    );
    assert_eq!(heap.values.total_slots(), 20);
    heap.verify();
}

#[test]
fn a_heap_cap_does_not_round_the_sum_of_two_ranges_again() {
    // Nine slots remain. These ranges occupy six and three.
    let mut heap = capped_heap_with_arrays(&[16, 4, 3]);
    let object = heap
        .alloc_object_with_elements(ObjectKind::Ordinary, None, 6, 3)
        .unwrap();
    heap.roots().push(Value::object(object));
    assert_eq!(heap.header(object).slots().len, 6);
    assert_eq!(heap.header(object).elements().len, 3);
    assert_eq!(heap.values.total_slots(), 32);
    assert!(heap.bytes() <= heap.gc.limits.max_bytes);
    heap.verify();
}

#[test]
fn growth_charges_each_of_two_ranges_rounded_independently() {
    let mut heap = manual_heap();
    let room = &mut Room::unbounded();
    // Leave twelve slots of spare capacity. Rounding 5 + 7 as one request
    // would fit, but the real allocations take six and eight slots.
    heap.values.alloc(16, room);
    heap.values.alloc(4, room);
    let before = heap.values.bytes();
    let estimate = heap.growth_bytes(&Need {
        values: [5, 7],
        ..Need::default()
    });
    heap.values.alloc(5, room);
    heap.values.alloc(7, room);
    assert!(heap.values.bytes() > before);
    assert_eq!(estimate, heap.values.bytes() - before);
}

#[test]
fn sweep_skips_compaction_when_scratch_would_exceed_the_cap() {
    let mut heap = manual_heap();
    heap.gc.min_heap = 64 << 10;
    heap.alloc_array(None, 65_536).unwrap();
    let object = heap.alloc_array(None, 1).unwrap();
    heap.roots().push(Value::object(object));
    heap.set_element(object, 0, Value::int32(9)).unwrap();
    let prefix = heap.header(object).elements().start;
    heap.gc.limits.max_bytes = heap.bytes();
    heap.collect();
    heap.verify();
    assert_eq!(heap.header(object).elements().start, prefix);
    assert_eq!(heap.get_element(object, 0), Value::int32(9));
    heap.gc.limits.max_bytes = usize::MAX;
    heap.collect();
    heap.verify();
    assert_eq!(heap.header(object).elements().start, 0);
    assert_eq!(heap.get_element(object, 0), Value::int32(9));
}

#[test]
fn compacted_offsets_cover_overlapping_runs_and_word_boundaries() {
    let mut heap = manual_heap();
    let mut live = Vec::new();
    for n in 0..150 {
        let len = [1, 3, 6, 16, 64, 12, 2][n % 7];
        let object = heap.alloc_array(None, len).unwrap();
        if n % 4 == 0 || n % 7 == 1 {
            continue;
        }
        heap.set_element(object, len - 1, Value::int32(n as i32))
            .unwrap();
        heap.roots().push(Value::object(object));
        live.push((object, len, Value::int32(n as i32)));
    }
    heap.collect();
    #[cfg(not(feature = "gc-stress"))]
    assert!(heap.compact_values(0));
    heap.verify();
    let mut at = 0;
    for (object, len, value) in live {
        assert_eq!(heap.header(object).elements().start, at);
        assert_eq!(heap.get_element(object, len - 1), value);
        at += len;
    }
    assert_eq!(heap.values.total_slots(), at as usize);
}

#[test]
#[cfg(not(feature = "gc-stress"))]
fn configurable_compaction_threshold_is_inclusive_with_a_minimum_hole_size() {
    for (threshold, hole, tail, moved) in [
        (0, 1024, 3072, false),
        (25, 1024, 3072, true),
        (26, 1024, 3072, false),
        (25, 512, 512, false),
    ] {
        let mut heap = manual_heap();
        heap.gc.compact_fragmentation_pct = threshold;
        heap.alloc_array(None, hole).unwrap();
        let survivor = heap.alloc_array(None, tail).unwrap();
        heap.roots().push(Value::object(survivor));
        heap.collect();
        heap.verify();
        assert_eq!(heap.header(survivor).elements().start == 0, moved);
    }
}
