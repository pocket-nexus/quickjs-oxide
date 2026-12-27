use alloc::boxed::Box;

use super::super::object::InternalData;
use super::super::table::Table;
use super::*;

#[test]
fn permanent_atom_prefix_stops_at_unpinned_strings() {
    use crate::heap::AtomMode;
    let mut heap = Heap::default();
    for name in ["first", "second", "third"] {
        heap.intern(name).unwrap();
    }
    assert_eq!(heap.pinned_prefix, 3);
    assert_eq!(heap.pinned_atoms.capacity(), 0);
    heap.set_atom_mode(AtomMode::Weak);
    let gap = heap.intern("temporary").unwrap();
    heap.roots().push(Value::string(gap));
    let tail = heap.intern_pinned("permanent").unwrap();
    heap.pin_atom(tail);
    assert_eq!(heap.pinned_prefix, 3);
    assert_eq!(heap.pinned_atoms, [tail]);
    heap.roots().pop_one();
    heap.collect();
    assert!(!heap.is_live(Value::string(gap)));
    heap.collect(); // Release the slot from the stress-mode quarantine.
    let reused = heap.intern_pinned("replacement").unwrap();
    assert_eq!(reused, gap);
    assert_eq!(heap.pinned_prefix, 4);
    heap.collect();
    assert_eq!(heap.intern("permanent"), Ok(tail));
    assert_eq!(heap.report().pinned_atoms, 5);
    heap.verify();
}

#[test]
fn pending_closure_survives_an_oom_halfway_through_its_properties() {
    use crate::{PropertyFlags, PropertyKey};
    let mut heap = Heap::default();
    let function = heap.alloc_function_with(None, None, 0).unwrap();
    heap.roots().push(Value::object(function));
    let flags = PropertyFlags::data(false, false, true);
    let entries = [
        (PropertyKey::index(0).unwrap(), flags),
        (PropertyKey::index(1).unwrap(), flags),
    ];
    let pending = heap.pending_closure_shape(function, &entries).unwrap();
    heap.pending_closure_shapes[0] = Some(pending);
    heap.collect();
    assert_eq!(heap.shapes.growth_for(1, &heap.gc.room), 0);
    assert_ne!(heap.shapes.growth_for(2, &heap.gc.room), 0);
    // Provide the two slots, but room for at most one new shape.
    let need = Need {
        values: [2, 0],
        ..Need::default()
    };
    heap.gc.limits.max_bytes = heap.bytes() + heap.growth_bytes(&need);
    let values = [Value::TRUE, Value::FALSE];
    let result = heap.unpend_closure(function, None, &values);
    assert_eq!(result, Err(HeapError::OutOfMemory));
    assert!(heap.is_pending_closure(function));
    assert_eq!(heap.shape_of(function), pending);
    heap.gc.limits.max_bytes = usize::MAX;
    heap.unpend_closure(function, None, &values).unwrap();
    assert!(!heap.is_pending_closure(function));
    for (i, (key, flags)) in entries.into_iter().enumerate() {
        assert_eq!(heap.lookup_own(function, key), Some((i as u32, flags)));
        assert_eq!(heap.get_slot(function, i as u32), values[i]);
    }
}

#[test]
fn a_shared_buffer_reserves_the_control_block_even_at_length_zero() {
    use crate::heap::buffer::{Buffer, SharedBytes};

    let backing = Buffer::shared(0, Some(4096));
    let control = size_of::<SharedBytes>() + 2 * size_of::<usize>();
    assert_eq!(backing.owned_bytes(), 4096 + control);
    let bytes = InternalData::Buffer(Box::new(backing)).owned_bytes();
    assert_eq!(bytes, size_of::<Buffer>() + control + 4096);
    assert_eq!(Buffer::owned(0, Some(4096)).owned_bytes(), 0);
}

#[test]
fn cap_includes_the_bitmaps_of_a_growing_arena() {
    let mut heap = Heap::default();
    let baseline = heap.bytes();
    heap.gc.limits.max_bytes = baseline + heap.symbols.growth_bytes(1);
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

#[test]
fn an_explicit_collection_does_not_push_a_full_heap_over_the_cap() {
    let mut heap = Heap::default();
    let anchor = heap.alloc_array(None, 256).unwrap();
    heap.roots().push(Value::object(anchor));
    heap.gc.limits.max_bytes = heap.bytes();
    heap.collect();
    assert!(heap.bytes() <= heap.gc.limits.max_bytes);
    assert!(heap.is_live(Value::object(anchor)));
    heap.verify();
}

#[test]
fn compact_growth_survives_manual_gc_and_budget_resets() {
    let mut heap = Heap::default();
    heap.gc.room.compact_growth = true;
    let reserved = heap.bytes();
    heap.gc.configure(128 << 10, 0.5, reserved);
    heap.set_gc_manual(true);
    heap.collect();
    heap.set_gc_manual(false);
    for _ in 0..9 {
        let symbol = heap.alloc_symbol(None, true).unwrap();
        heap.roots().push(Value::symbol(symbol));
    }
    // Compact capacity grows 4, 8, 12. Default capacity would reach 16.
    assert_eq!(heap.symbols.growth_for(3, &heap.gc.room), 0);
    assert!(heap.symbols.growth_for(4, &heap.gc.room) > 0);
}

#[test]
fn cap_counts_named_slots_and_elements_as_separate_allocations() {
    let mut heap = Heap::default();
    let anchor = heap.alloc_array(None, 24).unwrap();
    heap.roots().push(Value::object(anchor));
    heap.collect();
    heap.gc.limits.max_bytes = heap.bytes();
    // Eight slots remain. Five named slots need eight, plus three elements.
    assert_eq!(
        heap.alloc_object_with_elements(ObjectKind::Ordinary, None, 5, 3),
        Err(HeapError::OutOfMemory)
    );
    assert_eq!(heap.values.total_slots(), 24);
    assert!(heap.bytes() <= heap.gc.limits.max_bytes);
}

#[test]
fn cap_rejects_unrepresentable_ranges_without_changing_the_object() {
    let mut heap = Heap::new(HeapLimits {
        max_bytes: 64 << 10,
    });
    let array = heap.alloc_array(None, 4).unwrap();
    heap.roots().push(Value::object(array));
    assert_eq!(
        heap.alloc_array(None, u32::MAX),
        Err(HeapError::OutOfMemory)
    );
    assert_eq!(
        heap.set_element(array, u32::MAX, Value::TRUE),
        Err(HeapError::OutOfMemory)
    );
    assert_eq!(heap.array_length(array), 0);
    heap.verify();
}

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

fn rooted_node(heap: &mut Heap) -> Value {
    let value = Value::object(heap.alloc_scope(None, 2).unwrap().object());
    heap.roots().push(value);
    value
}

fn rooted_weak(heap: &mut Heap, tag: InternalTag, slots: &[Value]) -> crate::ObjectId {
    let data = match tag {
        InternalTag::WeakMap => InternalData::Table(Box::new(Table::new(2))),
        InternalTag::WeakSet => InternalData::Table(Box::new(Table::new(1))),
        _ => InternalData::None,
    };
    let object = heap
        .alloc_internal(ObjectKind::Builtin, tag, None, 0, slots, data, 0)
        .unwrap();
    heap.roots().push(Value::object(object));
    object
}

#[test]
fn ephemerons_cross_tables_and_symbol_keys_in_either_order() {
    for reverse in [false, true] {
        let mut heap = Heap::default();
        let a = rooted_weak(&mut heap, InternalTag::WeakMap, &[]);
        let b = rooted_weak(&mut heap, InternalTag::WeakMap, &[]);
        let late = rooted_weak(&mut heap, InternalTag::WeakMap, &[]);
        let set = rooted_weak(&mut heap, InternalTag::WeakSet, &[]);
        let seed = rooted_node(&mut heap);
        let key = rooted_node(&mut heap);
        let desc = heap.alloc_string("description").unwrap();
        heap.roots().push(Value::string(desc));
        let symbol = Value::symbol(heap.alloc_symbol(Some(desc), false).unwrap());
        heap.roots().push(symbol);
        let parent = rooted_node(&mut heap);
        let child = rooted_node(&mut heap);
        let tail = rooted_node(&mut heap);
        let dead = rooted_node(&mut heap);
        let weak = rooted_weak(&mut heap, InternalTag::WeakRef, &[tail]);

        // The first table visited can install a waiter before a key is
        // discovered during the same pass. Two maps wait for the symbol.
        heap.table_set(a, seed, key).unwrap();
        heap.table_set(b, key, symbol).unwrap();
        heap.table_set(a, symbol, parent).unwrap();
        heap.table_set(b, symbol, Value::object(late)).unwrap();
        heap.set_slot(parent.as_object().unwrap(), 0, child);
        heap.set_slot(parent.as_object().unwrap(), 1, child);
        heap.table_set(late, child, tail).unwrap();
        heap.table_set(a, dead, dead).unwrap();
        heap.table_set(set, symbol, Value::UNDEFINED).unwrap();
        heap.table_set(set, dead, Value::UNDEFINED).unwrap();

        heap.roots().truncate(RootMark(0));
        for map in if reverse { [a, b] } else { [b, a] } {
            heap.roots().push(Value::object(map));
        }
        heap.roots().push(Value::object(set));
        heap.roots().push(Value::object(weak));
        let roots = heap.roots().mark();
        heap.roots().push(seed);
        heap.roots().push(seed);
        let live = [
            seed,
            key,
            symbol,
            Value::string(desc),
            parent,
            child,
            Value::object(late),
            tail,
        ];
        heap.collect();
        heap.verify();
        for value in live {
            assert!(heap.is_live(value), "missing {value:?}, reverse={reverse}");
        }
        assert!(!heap.is_live(dead));
        assert_eq!(heap.table(a).len(), 2);
        assert_eq!(heap.table(set).len(), 1);
        assert_eq!(heap.table_get(late, child), Some(tail));
        assert_eq!(heap.internal_slot(weak, 0), tail);

        heap.roots().truncate(roots);
        heap.collect();
        heap.verify();
        for value in live {
            assert!(
                !heap.is_live(value),
                "retained {value:?}, reverse={reverse}"
            );
        }
        assert_eq!(heap.live_objects(), 4);
        for map in [a, b, set] {
            assert!(heap.table(map).is_empty());
        }
        assert_eq!(heap.internal_slot(weak, 0), Value::UNDEFINED);
    }
}

#[test]
fn reversed_ephemeron_chain_and_shared_cycle_are_iterative() {
    let mut heap = Heap::default();
    let map = rooted_weak(&mut heap, InternalTag::WeakMap, &[]);
    let roots = heap.roots().mark();
    // Collecting before each allocation makes the stress setup quadratic.
    let count = if cfg!(feature = "gc-stress") {
        64
    } else {
        32_768
    };
    let keys: Vec<_> = (0..count).map(|_| rooted_node(&mut heap)).collect();
    for pair in keys.windows(2).rev() {
        heap.table_set(map, pair[0], pair[1]).unwrap();
    }
    let mut head = keys[0];
    for _ in 0..count {
        let node = rooted_node(&mut heap);
        heap.set_slot(node.as_object().unwrap(), 0, head);
        heap.set_slot(node.as_object().unwrap(), 1, head);
        head = node;
    }
    heap.set_slot(keys[count - 1].as_object().unwrap(), 0, head);
    heap.roots().truncate(roots);
    heap.roots().push(head);
    heap.collect();
    heap.verify();
    assert_eq!(heap.live_objects(), 1 + 2 * count);
    assert!(keys.iter().all(|&k| heap.is_live(k)));
    heap.roots().truncate(roots);
    heap.collect();
    heap.verify();
    assert_eq!(heap.live_objects(), 1);
    assert!(heap.table(map).is_empty());
}

#[test]
fn shared_registry_queues_each_cell_once_after_pending_jobs() {
    use crate::vm::jobs::Job;

    let mut heap = Heap::default();
    let callback = Value::object(heap.alloc_function_with(None, None, 0).unwrap());
    heap.roots().push(callback);
    let target = rooted_node(&mut heap);
    let token = rooted_node(&mut heap);
    let held = rooted_node(&mut heap);
    let weak = rooted_weak(&mut heap, InternalTag::WeakRef, &[target]);
    let registry = rooted_weak(
        &mut heap,
        InternalTag::FinalizationRegistry,
        &[
            callback,
            target,
            held,
            token,
            target,
            Value::int32(2),
            Value::EMPTY,
        ],
    );
    heap.jobs.push_back(Job::Call {
        function: callback,
        this: Value::UNDEFINED,
        args: vec![Value::int32(0)],
    });
    heap.roots().truncate(RootMark(0));
    heap.roots().push(Value::object(weak));
    heap.roots().push(Value::object(registry));
    heap.roots().push(Value::object(registry));
    let keep = heap.handles().create(target);
    heap.collect();
    assert!(!heap.is_live(token));
    assert!(heap.internal_slot(registry, 3).is_empty());
    assert_eq!(heap.jobs.len(), 1);
    assert_eq!(heap.internal_slot(weak, 0), target);
    heap.handles().release(keep);
    for _ in 0..3 {
        heap.collect();
        heap.verify();
        assert!(!heap.is_live(target));
        assert_eq!(heap.internal_slot(weak, 0), Value::UNDEFINED);
        assert!(heap.is_live(held));
        assert_eq!(heap.jobs.len(), 3);
        for (job, expected) in heap
            .jobs
            .iter()
            .zip([Value::int32(0), held, Value::int32(2)])
        {
            let Job::Call { function, args, .. } = job else {
                panic!("expected a call")
            };
            assert_eq!(*function, callback);
            assert_eq!(args.as_slice(), [expected]);
        }
    }
    heap.jobs.clear();
    heap.collect();
    assert!(!heap.is_live(held));
    assert!(heap.jobs.is_empty());
}

#[test]
fn discovery_schedules_one_scan_even_with_waiting_values() {
    let mut heap = Heap::default();
    let key = rooted_node(&mut heap);
    let parent = rooted_node(&mut heap);
    let child = rooted_node(&mut heap);
    heap.set_slot(parent.as_object().unwrap(), 0, child);
    heap.set_slot(parent.as_object().unwrap(), 1, key);
    heap.clear_marks();
    heap.gc.ephemerons.insert(key, vec![parent, parent]);
    heap.gc
        .enqueue_slice::<true, true>(&mut heap.objects, &[key, key, parent]);

    // Both objects are reachable and waiting for their sole scan. The
    // remaining strong edge can only be found by actually scanning parent.
    assert!(heap.gc.ephemerons.is_empty());
    assert!(heap.value_marked(key) && heap.value_marked(parent));
    assert!(!heap.value_marked(child));
    assert_eq!(heap.gc.mark_stack.len(), 2);
    heap.drain::<true, true>();
    assert!(heap.value_marked(child));
    assert!(heap.gc.mark_stack.is_empty());
}

#[test]
fn repeated_registry_edges_preserve_cleanup_order_across_registries() {
    use crate::vm::jobs::Job;

    let mut heap = Heap::default();
    let callback = Value::object(heap.alloc_function_with(None, None, 0).unwrap());
    heap.roots().push(callback);
    let target = rooted_node(&mut heap);
    let mut registry = |n| {
        Value::object(rooted_weak(
            &mut heap,
            InternalTag::FinalizationRegistry,
            &[callback, target, Value::int32(n), Value::EMPTY],
        ))
    };
    let a = registry(1);
    let b = registry(2);
    let array = heap.alloc_array(None, 3).unwrap();
    heap.roots().push(Value::object(array));
    for (i, value) in [a, b, a].into_iter().enumerate() {
        heap.set_element(array, i as u32, value).unwrap();
    }
    heap.roots().truncate(RootMark(0));
    heap.roots().push(Value::object(array));
    heap.collect();
    heap.verify();
    heap.collect();
    let held: Vec<_> = heap
        .jobs
        .iter()
        .map(|job| match job {
            Job::Call { args, .. } => args[0],
            _ => panic!("expected a finalization job"),
        })
        .collect();
    assert_eq!(held, [Value::int32(1), Value::int32(2)]);
}
