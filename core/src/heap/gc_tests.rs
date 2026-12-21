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

#[cfg(feature = "precise-rc")]
#[test]
fn retirement_only_credits_the_current_nominal_charge() {
    let mut heap = Heap::default();
    // Keep the same collection count in the stress build so this tests
    // quarantine independently of the collection-count guard.
    #[cfg(feature = "gc-stress")]
    {
        heap.gc.stress = false;
    }
    // Three named properties are charged as three values but stored in
    // four slots. Keep a separate live allocation in the same epoch.
    let symbol = heap.alloc_symbol(None, true).unwrap();
    heap.roots().push(Value::symbol(symbol));
    let other = heap.gc.allocated;
    let epoch = heap.gc.stats.collections;
    let charge = Need {
        objects: 1,
        values: [3, 0],
        ..Need::default()
    }
    .nominal_bytes();
    let id = heap.alloc_object(ObjectKind::Ordinary, None, 3).unwrap();
    let slots = heap.header(id).slots();
    assert_eq!(slots.len, 4);
    heap.values.free(slots);
    heap.objects.retire(id.index());
    assert_eq!(heap.gc.stats.collections, epoch);
    heap.gc.retire_local(epoch, 3);
    if cfg!(feature = "gc-stress") {
        assert_eq!(heap.gc.allocated, other + charge);
        assert_eq!(heap.report().retired_since_gc, 0);
    } else {
        assert_eq!(heap.gc.allocated, other);
        heap.set_gc_manual(true);
        heap.set_gc_manual(false);
        let report = heap.report();
        assert_eq!(report.allocated_since_gc, other + charge);
        assert_eq!(report.retired_since_gc, charge);
    }
    heap.collect();
    let symbol = heap.alloc_symbol(None, true).unwrap();
    heap.roots().push(Value::symbol(symbol));
    let current = heap.gc.allocated;
    heap.gc.retire_local(epoch, 3);
    assert_eq!(heap.gc.allocated, current);
    assert_eq!(heap.report().retired_since_gc, 0);
    heap.verify();
}
