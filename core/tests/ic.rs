//! The `GetField` cache (own, prototype and string-receiver entries), its
//! invalidation and its pruning at sweep. Every test checks the value read as
//! well as the entry, and passes under `--features gc-stress`.

use oxide_core::bytecode::builder::UnitLayout;
use oxide_core::bytecode::{CodeBuilder, Opcode, flags};
use oxide_core::heap::gc::HeapLimits;
use oxide_core::vm::ic::{IcEntry, LENGTH_TAG, STRING_RECEIVER_TAG};
use oxide_core::{
    Handle, Intrinsic, ObjectId, ObjectKind, PropertyFlags, PropertyKey, Runtime, RuntimeConfig,
    Value,
};

/// A runtime and a held function `(o) => o[key]` read through one
/// `GetField` site.
struct Reader {
    runtime: Runtime,
    function: Handle,
    site: usize,
}

impl Reader {
    fn new(name: &str) -> Reader {
        Self::with_config(name, RuntimeConfig::default())
    }

    fn with_config(name: &str, config: RuntimeConfig) -> Reader {
        let mut runtime = Runtime::with_config(config).unwrap();
        let key = key(&mut runtime, name);
        let mut builder = CodeBuilder::new();
        builder.ab_key(Opcode::GetField, 2, 1, key);
        builder.a(Opcode::Return, 2);
        let unit = builder.finish(UnitLayout {
            register_count: 3,
            parameter_count: 1,
            flags: flags::STRICT,
            ..UnitLayout::default()
        });
        let unit = runtime.publish(unit).unwrap();
        let function = runtime.instantiate(unit, &[&[]]).unwrap();
        let function = runtime.hold(Value::object(function));
        let site = runtime.code().get(unit).ic_base().unwrap() as usize;
        Reader {
            runtime,
            function,
            site,
        }
    }

    fn read(&mut self, receiver: Value) -> Value {
        let function = self.runtime.held(self.function);
        self.runtime
            .call(function, Value::UNDEFINED, &[receiver])
            .unwrap()
    }

    fn entry(&self) -> IcEntry {
        self.runtime.heap().ics().entry(self.site)
    }

    /// The filled entries of the site, monomorphic or in its polymorphic row.
    fn entries(&self) -> Vec<IcEntry> {
        let ics = self.runtime.heap().ics();
        match ics.poly_row(self.site) {
            Some(row) => row.iter().copied().filter(IcEntry::is_filled).collect(),
            None => Some(ics.entry(self.site))
                .filter(IcEntry::is_filled)
                .into_iter()
                .collect(),
        }
    }

    /// The entry filled for `object`'s current shape.
    fn entry_for(&self, object: ObjectId) -> IcEntry {
        let shape = self.shape(object);
        let entries = self.entries();
        *entries
            .iter()
            .find(|entry| entry.w0 == shape)
            .unwrap_or_else(|| panic!("no entry for shape {shape} in {entries:?}"))
    }

    /// A held ordinary object inheriting from `prototype`.
    fn object(&mut self, prototype: Option<ObjectId>) -> ObjectId {
        let heap = self.runtime.heap_mut();
        let object = heap
            .alloc_object(ObjectKind::Ordinary, prototype, 4)
            .unwrap();
        heap.handles().create(Value::object(object));
        object
    }

    fn add(&mut self, object: ObjectId, name: &str, value: i32) {
        let key = key(&mut self.runtime, name);
        self.runtime
            .heap_mut()
            .add_property(object, key, PropertyFlags::DEFAULT, Value::int32(value))
            .unwrap();
    }

    fn shape(&self, object: ObjectId) -> u32 {
        self.runtime.heap().shape_of(object).index()
    }
}

fn key(runtime: &mut Runtime, name: &str) -> PropertyKey {
    runtime.heap_mut().property_key(name).unwrap()
}

#[test]
fn an_own_read_fills_and_then_hits() {
    let mut reader = Reader::new("x");
    let object = reader.object(None);
    reader.add(object, "x", 1);
    assert!(reader.entry().is_empty());
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    let filled = reader.entry();
    assert_eq!(filled.w0, reader.shape(object));
    assert_eq!(filled.w1, u32::MAX, "an own hit has no holder");
    // A hit reads the slot live and leaves the entry alone.
    let x = key(&mut reader.runtime, "x");
    let (slot, _) = reader.runtime.heap().lookup_own(object, x).unwrap();
    reader
        .runtime
        .heap_mut()
        .set_slot(object, slot, Value::int32(5));
    assert_eq!(reader.read(Value::object(object)), Value::int32(5));
    assert_eq!(reader.entry(), filled);
}

#[test]
fn a_full_heap_can_read_a_different_shape_without_growing_the_cache() {
    let mut reader = Reader::new("x");
    let first = reader.object(None);
    reader.add(first, "x", 1);
    let second = reader.object(None);
    reader.add(second, "other", 3);
    reader.add(second, "x", 2);
    assert_eq!(reader.read(Value::object(first)), Value::int32(1));
    reader.runtime.run_gc();
    let cap = reader.runtime.heap().bytes();
    let caches = reader.runtime.heap().ics().bytes();
    reader.runtime.heap_mut().gc_mut().limits.max_bytes = cap;
    assert_eq!(reader.read(Value::object(second)), Value::int32(2));
    assert_eq!(reader.runtime.heap().ics().bytes(), caches);
    assert!(reader.runtime.heap().bytes() <= cap);
    reader.runtime.heap_mut().gc_mut().limits = HeapLimits::default();
    assert_eq!(reader.read(Value::object(second)), Value::int32(2));
    assert_eq!(reader.read(Value::object(first)), Value::int32(1));
    assert_eq!(reader.entries().len(), 2);
}

/// Advance one site past its polymorphic row, before its first shared fill.
fn megamorphic_reader(config: RuntimeConfig, count: usize) -> (Reader, Vec<Value>) {
    use oxide_core::vm::ic::{MEGA_TAG, POLY};
    let mut reader = Reader::with_config("x", config);
    let objects: Vec<_> = (0..count)
        .map(|index| {
            let object = reader.object(None);
            reader.add(object, &format!("p{index}"), 0);
            reader.add(object, "x", index as i32);
            Value::object(object)
        })
        .collect();
    let initial = reader.runtime.heap().ics().bytes();
    assert_eq!(reader.read(objects[0]), Value::int32(0));
    assert_eq!(reader.runtime.heap().ics().bytes(), initial);
    for (index, &object) in objects[..POLY].iter().enumerate().skip(1) {
        assert_eq!(reader.read(object), Value::int32(index as i32));
    }
    let poly = reader.runtime.heap().ics().bytes();
    assert_eq!(reader.read(objects[POLY]), Value::int32(POLY as i32));
    assert_eq!(reader.entry().w0, MEGA_TAG);
    assert_eq!(reader.runtime.heap().ics().bytes(), poly);
    (reader, objects)
}

#[test]
fn a_megamorphic_read_can_skip_the_shared_table_at_the_cap() {
    use oxide_core::vm::ic::POLY;
    for (config, bytes) in [
        (RuntimeConfig::default(), 96 * 1024),
        (RuntimeConfig::low_memory(), 6 * 1024),
    ] {
        let (mut reader, objects) = megamorphic_reader(config, POLY + 2);
        let cap = reader.runtime.heap().bytes();
        let caches = reader.runtime.heap().ics().bytes();
        let last = objects[POLY + 1];
        reader.runtime.heap_mut().gc_mut().limits.max_bytes = cap;
        assert_eq!(reader.read(last), Value::int32(POLY as i32 + 1));
        assert!(reader.runtime.heap().bytes() <= cap);
        assert_eq!(reader.runtime.heap().ics().bytes(), caches);
        reader.runtime.heap_mut().gc_mut().limits.max_bytes = cap + bytes;
        assert_eq!(reader.read(last), Value::int32(POLY as i32 + 1));
        assert_eq!(reader.runtime.heap().ics().bytes(), caches + bytes);
        assert!(reader.runtime.heap().bytes() <= cap + bytes);
        assert_eq!(reader.read(last), Value::int32(POLY as i32 + 1));
    }
}

#[test]
fn compact_megamorphic_reads_grow_only_when_the_next_step_fits() {
    let (mut reader, objects) = megamorphic_reader(RuntimeConfig::low_memory(), 384);
    reader.runtime.run_gc();
    let cap = reader.runtime.heap().bytes();
    let caches = reader.runtime.heap().ics().bytes();
    for bytes in [6 * 1024, 12 * 1024] {
        reader.runtime.heap_mut().gc_mut().limits.max_bytes = cap + bytes;
        for (index, &object) in objects.iter().enumerate() {
            assert_eq!(reader.read(object), Value::int32(index as i32));
        }
        let heap = reader.runtime.heap();
        assert_eq!(heap.ics().bytes(), caches + bytes);
        assert!(heap.bytes() <= cap + bytes);
    }
}

#[test]
fn a_shape_change_on_the_receiver_misses_and_refills() {
    let mut reader = Reader::new("x");
    let object = reader.object(None);
    reader.add(object, "x", 1);
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    let before = reader.entry().w0;
    reader.add(object, "y", 2);
    assert_ne!(reader.shape(object), before);
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    assert_eq!(reader.entry_for(object).w1, u32::MAX);
    // An object of another layout with the same key reads its own slot.
    let other = reader.object(None);
    reader.add(other, "z", 3);
    reader.add(other, "x", 4);
    assert_eq!(reader.read(Value::object(other)), Value::int32(4));
}

/// `object -> middle -> top`, with `x` on `top`.
fn chain(reader: &mut Reader) -> (ObjectId, ObjectId, ObjectId) {
    let top = reader.object(None);
    reader.add(top, "x", 1);
    let middle = reader.object(Some(top));
    reader.add(middle, "m", 0);
    let object = reader.object(Some(middle));
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    let entry = reader.entry_for(object);
    assert_eq!(entry.w1, top.index());
    assert!(reader.runtime.heap().cell_is_valid(cell(entry)));
    (object, middle, top)
}

fn cell(entry: IcEntry) -> oxide_core::ValidityCellId {
    entry.cell()
}

#[test]
fn a_prototype_read_hits_through_the_cell() {
    let mut reader = Reader::new("x");
    let (object, _, top) = chain(&mut reader);
    let filled = reader.entry_for(object);
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    assert_eq!(reader.entry_for(object), filled);
    // The holder's slot is read live.
    let x = key(&mut reader.runtime, "x");
    let (slot, _) = reader.runtime.heap().lookup_own(top, x).unwrap();
    reader
        .runtime
        .heap_mut()
        .set_slot(top, slot, Value::int32(7));
    assert_eq!(reader.read(Value::object(object)), Value::int32(7));
}

#[test]
fn adding_to_any_prototype_invalidates() {
    let mut reader = Reader::new("x");
    let (object, middle, _) = chain(&mut reader);
    let old = reader.entry_for(object);
    // A shadowing property on the middle prototype.
    reader.add(middle, "x", 2);
    assert!(!reader.runtime.heap().cell_is_valid(cell(old)));
    assert_eq!(reader.read(Value::object(object)), Value::int32(2));
    assert_eq!(reader.entry_for(object).w1, middle.index());
    // An unrelated property on the top prototype.
    let (object, _, top) = chain(&mut reader);
    reader.add(top, "unrelated", 3);
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    assert!(
        reader
            .runtime
            .heap()
            .cell_is_valid(cell(reader.entry_for(object)))
    );
}

#[test]
fn deleting_from_a_prototype_invalidates() {
    let mut reader = Reader::new("x");
    let (object, _, top) = chain(&mut reader);
    let x = key(&mut reader.runtime, "x");
    reader.runtime.heap_mut().delete_property(top, x).unwrap();
    assert_eq!(reader.read(Value::object(object)), Value::UNDEFINED);
}

#[test]
fn reflagging_a_prototype_property_invalidates() {
    let mut reader = Reader::new("x");
    let (object, middle, _) = chain(&mut reader);
    let old = reader.entry_for(object);
    let m = key(&mut reader.runtime, "m");
    reader
        .runtime
        .heap_mut()
        .set_property_flags(middle, m, PropertyFlags::data(false, false, false))
        .unwrap();
    assert!(!reader.runtime.heap().cell_is_valid(cell(old)));
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    assert!(
        reader
            .runtime
            .heap()
            .cell_is_valid(cell(reader.entry_for(object)))
    );
}

#[test]
fn set_prototype_on_the_chain_invalidates() {
    let mut reader = Reader::new("x");
    let (object, middle, _) = chain(&mut reader);
    let other = reader.object(None);
    reader.add(other, "x", 9);
    reader
        .runtime
        .heap_mut()
        .set_prototype(middle, Some(other))
        .unwrap();
    assert_eq!(reader.read(Value::object(object)), Value::int32(9));
    assert_eq!(reader.entry_for(object).w1, other.index());
    // And on the receiver itself, which changes its shape.
    let (object, _, _) = chain(&mut reader);
    reader
        .runtime
        .heap_mut()
        .set_prototype(object, Some(other))
        .unwrap();
    assert_eq!(reader.read(Value::object(object)), Value::int32(9));
}

#[test]
fn dictionary_receivers_cache_with_validity_cell_and_misses_stay_uncached() {
    let mut reader = Reader::new("x");
    let object = reader.object(None);
    reader.add(object, "x", 1);
    reader.add(object, "y", 2);
    let y = key(&mut reader.runtime, "y");
    reader
        .runtime
        .heap_mut()
        .delete_property(object, y)
        .unwrap();
    assert!(reader.runtime.heap().is_dictionary(object));
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    let entry = reader.entry();
    assert_eq!(entry.w0, reader.shape(object));
    assert_eq!(entry.w1, object.index());
    assert!(reader.runtime.heap().cell_is_valid(cell(entry)));
    // Live slot update is observed on hit without refilling.
    let x = key(&mut reader.runtime, "x");
    let (slot, _) = reader.runtime.heap().lookup_own(object, x).unwrap();
    reader
        .runtime
        .heap_mut()
        .set_slot(object, slot, Value::int32(11));
    assert_eq!(reader.read(Value::object(object)), Value::int32(11));
    assert_eq!(reader.entry(), entry);
    // Complete misses on ordinary and dictionary objects stay uncached.
    let mut miss_reader = Reader::new("missing");
    let empty = miss_reader.object(None);
    assert_eq!(miss_reader.read(Value::object(empty)), Value::UNDEFINED);
    assert!(miss_reader.entry().is_empty());
    let dict_miss = miss_reader.object(None);
    miss_reader.add(dict_miss, "a", 1);
    let a = key(&mut miss_reader.runtime, "a");
    miss_reader
        .runtime
        .heap_mut()
        .delete_property(dict_miss, a)
        .unwrap();
    assert!(miss_reader.runtime.heap().is_dictionary(dict_miss));
    assert_eq!(miss_reader.read(Value::object(dict_miss)), Value::UNDEFINED);
    assert!(miss_reader.entry().is_empty());
    // The global object is a dictionary from creation and caches with its cell.
    let global = reader.runtime.global_object();
    reader.add(global, "x", 3);
    assert_eq!(reader.read(Value::object(global)), Value::int32(3));
    let global_entry = reader.entry_for(global);
    assert_eq!(global_entry.w1, global.index());
    assert!(reader.runtime.heap().cell_is_valid(cell(global_entry)));
}

#[test]
fn array_length_is_not_cached_as_a_slot() {
    let mut reader = Reader::new("length");
    let array = reader.runtime.new_array(4).unwrap();
    reader
        .runtime
        .heap_mut()
        .handles()
        .create(Value::object(array));
    reader
        .runtime
        .heap_mut()
        .push_element(array, Value::int32(1))
        .unwrap();
    assert_eq!(reader.read(Value::object(array)), Value::int32(1));
    reader
        .runtime
        .heap_mut()
        .push_element(array, Value::int32(2))
        .unwrap();
    assert_eq!(reader.read(Value::object(array)), Value::int32(2));
    // An ordinary object's own `length` is a slot like any other.
    let object = reader.object(None);
    reader.add(object, "length", 7);
    assert_eq!(reader.read(Value::object(object)), Value::int32(7));
    assert_eq!(reader.read(Value::object(array)), Value::int32(2));
}

#[test]
fn string_receivers_cache_their_prototype_chain() {
    let mut reader = Reader::new("method");
    let string_prototype = reader.runtime.intrinsic(Intrinsic::StringPrototype);
    let object_prototype = reader.runtime.intrinsic(Intrinsic::ObjectPrototype);
    reader.add(string_prototype, "method", 1);
    let text = reader.runtime.heap_mut().intern_pinned("abc").unwrap();
    let string = Value::string(text);
    assert_eq!(reader.read(string), Value::int32(1));
    let entry = reader.entry();
    assert_eq!(entry.w0, STRING_RECEIVER_TAG);
    assert_eq!(entry.w1, string_prototype.index());
    assert_eq!(reader.read(string), Value::int32(1));
    assert_eq!(reader.entry(), entry);
    // A change to `%String.prototype%` clears the cell.
    reader.add(string_prototype, "other", 2);
    assert!(!reader.runtime.heap().cell_is_valid(cell(entry)));
    assert_eq!(reader.read(string), Value::int32(1));
    assert!(reader.runtime.heap().cell_is_valid(cell(reader.entry())));
    // A method found on `%Object.prototype%`, then shadowed.
    let mut reader = Reader::new("shared");
    let string_prototype = reader.runtime.intrinsic(Intrinsic::StringPrototype);
    reader.add(object_prototype_of(&reader), "shared", 3);
    let text = reader.runtime.heap_mut().intern_pinned("abc").unwrap();
    assert_eq!(reader.read(Value::string(text)), Value::int32(3));
    assert_eq!(reader.entry().w1, object_prototype.index());
    reader.add(string_prototype, "shared", 4);
    assert_eq!(reader.read(Value::string(text)), Value::int32(4));
    // `length` on a string caches as the length entry.
    let mut reader = Reader::new("length");
    let text = reader.runtime.heap_mut().intern_pinned("abcd").unwrap();
    assert_eq!(reader.read(Value::string(text)), Value::int32(4));
    assert_eq!(reader.entry().w0, LENGTH_TAG);
    let other = reader.runtime.heap_mut().intern_pinned("xy").unwrap();
    assert_eq!(reader.read(Value::string(other)), Value::int32(2));
}

fn object_prototype_of(reader: &Reader) -> ObjectId {
    reader.runtime.intrinsic(Intrinsic::ObjectPrototype)
}

/// The recycled-id hazard: an entry filled for a shape that dies must not hit
/// for the shape that reuses its index.
#[test]
fn a_recycled_shape_does_not_hit_a_stale_entry() {
    let mut reader = Reader::new("x");
    let heap = reader.runtime.heap_mut();
    let mark = heap.roots().mark();
    let object = heap.alloc_object(ObjectKind::Ordinary, None, 4).unwrap();
    heap.roots().push(Value::object(object));
    for (index, name) in ["a", "b", "x"].into_iter().enumerate() {
        let key = heap.property_key(name).unwrap();
        heap.add_property(
            object,
            key,
            PropertyFlags::DEFAULT,
            Value::int32(index as i32),
        )
        .unwrap();
    }
    let dead_shape = heap.shape_of(object).index();
    assert_eq!(reader.read(Value::object(object)), Value::int32(2));
    assert_eq!(reader.entry().w0, dead_shape);
    // Drop every object of that shape (and of its parents) and collect: the
    // entry is pruned before the shape's index is freed.
    reader.runtime.heap_mut().roots().truncate(mark);
    reader.runtime.heap_mut().collect();
    assert!(reader.entry().is_empty());
    // Allocate shapes until one reuses the dead index (immediately without
    // stress; the stress collector quarantines freed indices for one
    // collection), then read through it.
    let mut reused = false;
    for round in 0..64 {
        let heap = reader.runtime.heap_mut();
        let object = heap.alloc_object(ObjectKind::Ordinary, None, 4).unwrap();
        heap.handles().create(Value::object(object));
        let name = format!("k{round}");
        let key = heap.property_key(&name).unwrap();
        heap.add_property(object, key, PropertyFlags::DEFAULT, Value::int32(-1))
            .unwrap();
        let shape = heap.shape_of(object).index();
        assert_eq!(reader.read(Value::object(object)), Value::UNDEFINED);
        reused |= shape == dead_shape;
        let heap = reader.runtime.heap_mut();
        let key = heap.property_key("x").unwrap();
        heap.add_property(object, key, PropertyFlags::DEFAULT, Value::int32(round))
            .unwrap();
        let shape = heap.shape_of(object).index();
        assert_eq!(reader.read(Value::object(object)), Value::int32(round));
        reused |= shape == dead_shape;
        if reused {
            break;
        }
    }
    if !cfg!(feature = "gc-stress") {
        assert!(reused, "the dead shape's index was not reused");
    }
}

/// An array's `length` is a length entry that reads each array's current
/// length; an ordinary object's `length` stays a slot.
#[test]
fn array_length_reads_through_the_length_entry() {
    let mut reader = Reader::new("length");
    let array = reader.runtime.new_array(4).unwrap();
    reader
        .runtime
        .heap_mut()
        .handles()
        .create(Value::object(array));
    assert_eq!(reader.read(Value::object(array)), Value::int32(0));
    assert_eq!(reader.entry().w0, LENGTH_TAG);
    reader
        .runtime
        .heap_mut()
        .push_element(array, Value::int32(1))
        .unwrap();
    assert_eq!(reader.read(Value::object(array)), Value::int32(1));
    let object = reader.object(None);
    reader.add(object, "length", 9);
    assert_eq!(reader.read(Value::object(object)), Value::int32(9));
    assert_eq!(reader.read(Value::object(array)), Value::int32(1));
}

/// A prototype in dictionary mode (more than 64 properties, or a deletion) is a
/// cacheable holder; its changes clear the cell.
#[test]
fn a_dictionary_prototype_is_a_cacheable_holder() {
    let mut reader = Reader::new("x");
    let top = reader.object(None);
    for index in 0..70 {
        reader.add(top, &format!("p{index}"), index);
    }
    reader.add(top, "x", 1);
    assert!(reader.runtime.heap().is_dictionary(top));
    let object = reader.object(Some(top));
    assert_eq!(reader.read(Value::object(object)), Value::int32(1));
    let entry = reader.entry_for(object);
    assert_eq!(entry.w1, top.index());
    // The slot is read live, and a change to the dictionary clears the cell.
    let x = key(&mut reader.runtime, "x");
    let (slot, _) = reader.runtime.heap().lookup_own(top, x).unwrap();
    reader
        .runtime
        .heap_mut()
        .set_slot(top, slot, Value::int32(2));
    assert_eq!(reader.read(Value::object(object)), Value::int32(2));
    reader.runtime.heap_mut().delete_property(top, x).unwrap();
    assert!(!reader.runtime.heap().cell_is_valid(entry.cell()));
    assert_eq!(reader.read(Value::object(object)), Value::UNDEFINED);
    reader.add(top, "x", 3);
    assert_eq!(reader.read(Value::object(object)), Value::int32(3));
}

/// Global accesses past the first 65,535 sites share `GLOBAL_NO_SITE`
/// (uncached), and each instruction accounts for its own misses rather than
/// inheriting the shared slot's total.
#[test]
fn shared_global_site_attributes_misses_per_instruction() {
    use oxide_core::vm::ic::{GLOBAL_NO_SITE, IcKind};

    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let global = runtime.global_object();
    let pinned = |rt: &mut Runtime, name: &str| {
        PropertyKey::atom(rt.heap_mut().intern_pinned(name).unwrap())
    };
    let filler = pinned(&mut runtime, "g_fill");
    let hot = pinned(&mut runtime, "g_hot");
    let once = pinned(&mut runtime, "g_once");
    let never = pinned(&mut runtime, "g_never");
    for (k, v) in [(hot, 10), (once, 20), (never, 30)] {
        runtime
            .heap_mut()
            .add_property(global, k, PropertyFlags::DEFAULT, Value::int32(v))
            .unwrap();
    }

    let mut builder = CodeBuilder::new();
    // Skip the first 65,535 global sites so the test runs only the shared tail.
    let tail_start = GLOBAL_NO_SITE + 1;
    builder.jump(Opcode::Jmp, tail_start);
    for _ in 0..GLOBAL_NO_SITE {
        builder.a_key(Opcode::GetGlobal, 2, filler);
    }
    // Loop `g_hot` 4 times: r1 = 4; loop: r2 = g_hot; r1 -= 1; if r1 != 0 goto loop.
    assert_eq!(builder.pc(), tail_start);
    builder.a_int(Opcode::LoadInt, 1, 4);
    let pc_hot = builder.a_key(Opcode::GetGlobal, 2, hot);
    builder.ab_int(Opcode::SubI, 1, 1, 1);
    builder.a_jump(Opcode::JTrue, 1, pc_hot);
    // Execute `g_once` once as a write, and skip `g_never`.
    let pc_once = builder.a_key(Opcode::SetGlobal, 2, once);
    let skip_end = pc_once + 3;
    builder.jump(Opcode::Jmp, skip_end);
    let pc_never = builder.a_key(Opcode::GetGlobal, 2, never);
    assert_eq!(builder.pc(), skip_end);
    builder.a(Opcode::Return, 2);

    let unit = builder.finish(UnitLayout {
        register_count: 3,
        flags: flags::STRICT,
        name: "many_globals".into(),
        ..UnitLayout::default()
    });
    assert_eq!(unit.code[pc_hot as usize].site(), Some(GLOBAL_NO_SITE));
    assert_eq!(unit.code[pc_once as usize].site(), Some(GLOBAL_NO_SITE));
    assert_eq!(unit.code[pc_never as usize].site(), Some(GLOBAL_NO_SITE));

    let unit_id = runtime.publish(unit).unwrap();
    let function = runtime.instantiate(unit_id, &[&[]]).unwrap();
    let handle = runtime.hold(Value::object(function));
    let result = runtime
        .call(runtime.held(handle), Value::UNDEFINED, &[])
        .unwrap();
    assert_eq!(result, Value::int32(10));
    let base = runtime.code().get(unit_id).ic_base().unwrap() as usize;
    assert!(
        runtime
            .heap()
            .ics()
            .entry(base + GLOBAL_NO_SITE as usize)
            .is_empty(),
        "GLOBAL_NO_SITE stays uncached"
    );

    if let Some(stats) = runtime.heap().ics().stats() {
        assert_eq!(stats.misses_at(unit_id, pc_hot), 4);
        assert_eq!(stats.misses_at(unit_id, pc_once), 1);
        assert_eq!(stats.misses_at(unit_id, pc_never), 0);
        assert_eq!(stats.unfilled[IcKind::Global as usize], 5);
    }
    if let Some(report) = runtime.ic_report(10) {
        let hot_line = format!("         4 misses  many_globals @{pc_hot} GetGlobal g_hot");
        let once_line = format!("         1 misses  many_globals @{pc_once} SetGlobal g_once");
        let hot_pos = report
            .find(&hot_line)
            .unwrap_or_else(|| panic!("missing hot line in:\n{report}"));
        let once_pos = report
            .find(&once_line)
            .unwrap_or_else(|| panic!("missing once line in:\n{report}"));
        assert!(hot_pos < once_pos, "hot should rank before once:\n{report}");
        assert!(
            !report.contains("g_never"),
            "unexecuted shared global site should not appear:\n{report}"
        );
    }
    runtime.release(handle);
}

/// A runtime and a held strict function `(o, v) => { o[key] = v; }` through
/// one `SetField` site.
struct Writer {
    runtime: Runtime,
    function: Handle,
    site: usize,
}

impl Writer {
    fn new(name: &str) -> Writer {
        let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
        let key = key(&mut runtime, name);
        let mut builder = CodeBuilder::new();
        builder.ab_key(Opcode::SetField, 1, 2, key);
        builder.a(Opcode::LoadUndefined, 3);
        builder.a(Opcode::Return, 3);
        let unit = builder.finish(UnitLayout {
            register_count: 4,
            parameter_count: 2,
            flags: flags::STRICT,
            ..UnitLayout::default()
        });
        let unit = runtime.publish(unit).unwrap();
        let function = runtime.instantiate(unit, &[&[]]).unwrap();
        let function = runtime.hold(Value::object(function));
        let site = runtime.code().get(unit).ic_base().unwrap() as usize;
        Writer {
            runtime,
            function,
            site,
        }
    }

    fn write(&mut self, receiver: Value, value: Value) -> Result<Value, oxide_core::Throw> {
        let function = self.runtime.held(self.function);
        self.runtime
            .call(function, Value::UNDEFINED, &[receiver, value])
    }

    fn entry(&self) -> IcEntry {
        self.runtime.heap().ics().entry(self.site)
    }

    fn dict_object(&mut self, prototype: Option<ObjectId>) -> ObjectId {
        let heap = self.runtime.heap_mut();
        let object = heap
            .alloc_object(ObjectKind::Ordinary, prototype, 4)
            .unwrap();
        heap.handles().create(Value::object(object));
        let tmp = key(&mut self.runtime, "__tmp");
        self.runtime
            .heap_mut()
            .add_property(object, tmp, PropertyFlags::DEFAULT, Value::int32(0))
            .unwrap();
        self.runtime
            .heap_mut()
            .delete_property(object, tmp)
            .unwrap();
        assert!(self.runtime.heap().is_dictionary(object));
        object
    }

    fn add(&mut self, object: ObjectId, name: &str, value: i32) {
        let k = key(&mut self.runtime, name);
        self.runtime
            .heap_mut()
            .add_property(object, k, PropertyFlags::DEFAULT, Value::int32(value))
            .unwrap();
    }
}

#[test]
fn dictionary_delete_readd_reorder_reflag_and_proto_invalidate_read_cache() {
    let mut reader = Reader::new("x");
    let proto1 = reader.object(None);
    reader.add(proto1, "x", 100);
    let proto2 = reader.object(None);
    reader.add(proto2, "x", 200);
    let obj = reader.object(Some(proto1));
    reader.add(obj, "a", 1);
    reader.add(obj, "x", 2);
    let a = key(&mut reader.runtime, "a");
    let x = key(&mut reader.runtime, "x");
    // Enter dictionary mode via delete.
    reader.runtime.heap_mut().delete_property(obj, a).unwrap();
    assert!(reader.runtime.heap().is_dictionary(obj));

    // Fill own dictionary read cache.
    assert_eq!(reader.read(Value::object(obj)), Value::int32(2));
    let e1 = reader.entry();
    assert_eq!(e1.w1, obj.index());
    assert!(reader.runtime.heap().cell_is_valid(cell(e1)));

    // Reorder invalidates the own cell.
    reader.runtime.heap_mut().reorder_dictionary(obj, &[x]);
    assert!(!reader.runtime.heap().cell_is_valid(cell(e1)));
    assert_eq!(reader.read(Value::object(obj)), Value::int32(2));
    let e2 = reader.entry();
    assert_ne!(cell(e2), cell(e1));
    assert!(reader.runtime.heap().cell_is_valid(cell(e2)));

    // Reflag (writable -> readonly) invalidates the own cell.
    reader
        .runtime
        .heap_mut()
        .set_property_flags(obj, x, PropertyFlags::data(false, true, true))
        .unwrap();
    assert!(!reader.runtime.heap().cell_is_valid(cell(e2)));
    assert_eq!(reader.read(Value::object(obj)), Value::int32(2));
    let e3 = reader.entry();
    assert!(reader.runtime.heap().cell_is_valid(cell(e3)));

    // Delete `x` and reuse its freed slot for `z`: must NOT read `z`, must fall
    // through to `proto1.x` (100) and cache the prototype read!
    reader.runtime.heap_mut().delete_property(obj, x).unwrap();
    assert!(!reader.runtime.heap().cell_is_valid(cell(e3)));
    reader.add(obj, "z", 999);
    assert_eq!(reader.read(Value::object(obj)), Value::int32(100));
    let e_proto = reader.entry();
    assert_eq!(e_proto.w1, proto1.index());
    assert!(reader.runtime.heap().cell_is_valid(cell(e_proto)));
    // Second read hits the cached prototype entry.
    assert_eq!(reader.read(Value::object(obj)), Value::int32(100));
    assert_eq!(reader.entry(), e_proto);

    // Changing prototype of dictionary receiver invalidates prototype cache.
    reader
        .runtime
        .heap_mut()
        .set_prototype(obj, Some(proto2))
        .unwrap();
    assert!(!reader.runtime.heap().cell_is_valid(cell(e_proto)));
    assert_eq!(reader.read(Value::object(obj)), Value::int32(200));
    let e_proto2 = reader.entry();
    assert_eq!(e_proto2.w1, proto2.index());

    // Mutating ancestor prototype invalidates dictionary prototype cache.
    reader
        .runtime
        .heap_mut()
        .delete_property(proto2, x)
        .unwrap();
    assert!(!reader.runtime.heap().cell_is_valid(cell(e_proto2)));
    assert_eq!(reader.read(Value::object(obj)), Value::UNDEFINED);

    // Re-adding `x` on dictionary receiver shadows prototype and gets fresh slot.
    reader.add(proto2, "x", 300);
    assert_eq!(reader.read(Value::object(obj)), Value::int32(300));
    let e_proto3 = reader.entry();
    reader.add(obj, "x", 42);
    assert!(!reader.runtime.heap().cell_is_valid(cell(e_proto3)));
    assert_eq!(reader.read(Value::object(obj)), Value::int32(42));
    assert_eq!(reader.entry().w1, obj.index());
}

#[test]
fn dictionary_set_cache_hits_and_invalidates_on_delete_reflag_and_reshape() {
    use oxide_core::vm::ic::IcKind;

    let mut writer = Writer::new("x");
    let obj = writer.dict_object(None);
    writer.add(obj, "x", 1);
    let x = key(&mut writer.runtime, "x");

    // First write fills; second write hits inline.
    writer.write(Value::object(obj), Value::int32(10)).unwrap();
    let e1 = writer.entry();
    assert_eq!(e1.w0, writer.runtime.heap().shape_of(obj).index());
    assert_eq!(e1.w1, u32::MAX);
    assert!(writer.runtime.heap().cell_is_valid(cell(e1)));

    let hits_before = writer
        .runtime
        .heap()
        .ics()
        .stats()
        .map(|s| s.mono_hits[IcKind::Set as usize]);
    writer.write(Value::object(obj), Value::int32(20)).unwrap();
    let (slot, _) = writer.runtime.heap().lookup_own(obj, x).unwrap();
    assert_eq!(writer.runtime.heap().get_slot(obj, slot), Value::int32(20));
    if let Some(before) = hits_before {
        let after = writer.runtime.heap().ics().stats().unwrap().mono_hits[IcKind::Set as usize];
        assert_eq!(after, before + 1);
    }

    // Reorder invalidates `SetField` cell.
    writer.runtime.heap_mut().reorder_dictionary(obj, &[x]);
    assert!(!writer.runtime.heap().cell_is_valid(cell(e1)));
    writer.write(Value::object(obj), Value::int32(25)).unwrap();
    assert_eq!(writer.runtime.heap().get_slot(obj, slot), Value::int32(25));

    // Delete `x`, reuse slot for `y`, then write `x`: must add `x` to a NEW
    // slot without overwriting `y`!
    writer.runtime.heap_mut().delete_property(obj, x).unwrap();
    writer.add(obj, "y", 777);
    writer.write(Value::object(obj), Value::int32(30)).unwrap();
    let y = key(&mut writer.runtime, "y");
    let (y_slot, _) = writer.runtime.heap().lookup_own(obj, y).unwrap();
    let (x_slot, _) = writer.runtime.heap().lookup_own(obj, x).unwrap();
    assert_ne!(y_slot, x_slot);
    assert_eq!(
        writer.runtime.heap().get_slot(obj, y_slot),
        Value::int32(777)
    );
    assert_eq!(
        writer.runtime.heap().get_slot(obj, x_slot),
        Value::int32(30)
    );

    // Fill cache again, then make `x` non-writable: strict write must throw!
    writer.write(Value::object(obj), Value::int32(31)).unwrap();
    let e2 = writer.entry();
    assert!(writer.runtime.heap().cell_is_valid(cell(e2)));
    writer
        .runtime
        .heap_mut()
        .set_property_flags(obj, x, PropertyFlags::data(false, true, true))
        .unwrap();
    assert!(!writer.runtime.heap().cell_is_valid(cell(e2)));
    assert!(writer.write(Value::object(obj), Value::int32(99)).is_err());
    assert_eq!(
        writer.runtime.heap().get_slot(obj, x_slot),
        Value::int32(31)
    );
}

#[test]
fn dictionary_gc_id_reuse_and_cell_reuse_never_hit_stale_entries() {
    let mut reader = Reader::new("x");
    let mut writer = Writer::new("x");

    // 1. Dictionary object dies, GC prunes entry, new dictionary reuses ShapeId.
    let dead_shape = {
        let heap = reader.runtime.heap_mut();
        let mark = heap.roots().mark();
        let obj = heap.alloc_object(ObjectKind::Ordinary, None, 4).unwrap();
        heap.roots().push(Value::object(obj));
        let k_a = heap.property_key("a").unwrap();
        let k_x = heap.property_key("x").unwrap();
        heap.add_property(obj, k_a, PropertyFlags::DEFAULT, Value::int32(1))
            .unwrap();
        heap.add_property(obj, k_x, PropertyFlags::DEFAULT, Value::int32(42))
            .unwrap();
        heap.delete_property(obj, k_a).unwrap();
        assert!(heap.is_dictionary(obj));
        let sid = heap.shape_of(obj).index();
        assert_eq!(reader.read(Value::object(obj)), Value::int32(42));
        assert_eq!(reader.entry().w0, sid);
        reader.runtime.heap_mut().roots().truncate(mark);
        reader.runtime.heap_mut().collect();
        assert!(reader.entry().is_empty());
        sid
    };

    let mut reused = false;
    for round in 0..64 {
        let obj = reader.object(None);
        reader.add(obj, "other", round);
        reader.add(obj, "tmp", 0);
        let tmp = key(&mut reader.runtime, "tmp");
        reader.runtime.heap_mut().delete_property(obj, tmp).unwrap();
        reused |= reader.shape(obj) == dead_shape;
        assert_eq!(reader.read(Value::object(obj)), Value::UNDEFINED);
        reader.add(obj, "x", round + 100);
        assert_eq!(reader.read(Value::object(obj)), Value::int32(round + 100));
        if reused {
            break;
        }
    }
    if !cfg!(feature = "gc-stress") {
        assert!(reused, "dead dictionary shape index was not reused");
    }

    // 2. Repeated invalidation + GC recycles the exact same ValidityCellId on
    //    both read and write sites without stale hits.
    let obj = writer.dict_object(None);
    writer.add(obj, "x", 1);
    let first_cell = {
        writer.write(Value::object(obj), Value::int32(2)).unwrap();
        cell(writer.entry())
    };
    let mut cell_reused = false;
    for i in 0..16 {
        let k_tmp = key(&mut writer.runtime, &format!("t{i}"));
        writer
            .runtime
            .heap_mut()
            .add_property(obj, k_tmp, PropertyFlags::DEFAULT, Value::int32(i))
            .unwrap();
        writer.runtime.heap_mut().collect();
        // Pruned because the invalidated cell was unreachable.
        assert!(writer.entry().is_empty());
        writer
            .write(Value::object(obj), Value::int32(i + 10))
            .unwrap();
        if cell(writer.entry()) == first_cell {
            cell_reused = true;
            break;
        }
    }
    if !cfg!(feature = "gc-stress") {
        assert!(cell_reused, "freed validity cell index was not reused");
    }
}

#[test]
fn dictionary_read_and_write_respect_tight_heap_cap() {
    let mut reader = Reader::new("x");
    let obj = reader.object(None);
    reader.add(obj, "a", 1);
    reader.add(obj, "x", 7);
    let a = key(&mut reader.runtime, "a");
    reader.runtime.heap_mut().delete_property(obj, a).unwrap();
    reader.runtime.run_gc();
    let cap = reader.runtime.heap().bytes();
    reader.runtime.heap_mut().gc_mut().limits.max_bytes = cap;
    // Must succeed without throwing OOM even if cell allocation cannot grow.
    assert_eq!(reader.read(Value::object(obj)), Value::int32(7));
    assert!(reader.runtime.heap().bytes() <= cap);

    let mut writer = Writer::new("x");
    let obj = writer.dict_object(None);
    writer.add(obj, "x", 1);
    writer.runtime.run_gc();
    let cap = writer.runtime.heap().bytes();
    writer.runtime.heap_mut().gc_mut().limits.max_bytes = cap;
    writer.write(Value::object(obj), Value::int32(9)).unwrap();
    let x = key(&mut writer.runtime, "x");
    let (slot, _) = writer.runtime.heap().lookup_own(obj, x).unwrap();
    assert_eq!(writer.runtime.heap().get_slot(obj, slot), Value::int32(9));
    assert!(writer.runtime.heap().bytes() <= cap);
}

#[test]
fn distinct_dictionary_objects_with_same_key_never_alias_through_poly_or_mega() {
    let mut reader = Reader::new("x");
    let mut dicts = Vec::new();
    for i in 0..8 {
        let obj = reader.object(None);
        for j in 0..=i {
            reader.add(obj, &format!("pad{j}"), j);
        }
        reader.add(obj, "x", i * 10 + 1);
        let pad0 = key(&mut reader.runtime, "pad0");
        reader
            .runtime
            .heap_mut()
            .delete_property(obj, pad0)
            .unwrap();
        assert!(reader.runtime.heap().is_dictionary(obj));
        dicts.push(obj);
    }
    // Exercise monomorphic -> polymorphic -> megamorphic reads across 8 dicts.
    for _ in 0..3 {
        for (i, &obj) in dicts.iter().enumerate() {
            assert_eq!(
                reader.read(Value::object(obj)),
                Value::int32(i as i32 * 10 + 1)
            );
        }
    }
    // Mutate one dictionary in the middle; others stay unaffected.
    let x = key(&mut reader.runtime, "x");
    reader
        .runtime
        .heap_mut()
        .delete_property(dicts[3], x)
        .unwrap();
    reader.add(dicts[3], "y", 999);
    assert_eq!(reader.read(Value::object(dicts[3])), Value::UNDEFINED);
    for (i, &obj) in dicts.iter().enumerate() {
        if i != 3 {
            assert_eq!(
                reader.read(Value::object(obj)),
                Value::int32(i as i32 * 10 + 1)
            );
        }
    }

    // Distinct dictionary objects on a single SetField site write to their own
    // slots through monomorphic, polymorphic and megamorphic states.
    let mut writer = Writer::new("x");
    let mut write_dicts = Vec::new();
    for i in 0..6 {
        let obj = writer.dict_object(None);
        for j in 0..=i {
            writer.add(obj, &format!("p{j}"), j);
        }
        writer.add(obj, "x", i);
        write_dicts.push(obj);
    }
    for round in 1..=3 {
        for (i, &obj) in write_dicts.iter().enumerate() {
            writer
                .write(Value::object(obj), Value::int32(round * 100 + i as i32))
                .unwrap();
        }
    }
    let wx = key(&mut writer.runtime, "x");
    for (i, &obj) in write_dicts.iter().enumerate() {
        let (slot, _) = writer.runtime.heap().lookup_own(obj, wx).unwrap();
        assert_eq!(
            writer.runtime.heap().get_slot(obj, slot),
            Value::int32(300 + i as i32)
        );
    }
}

#[test]
fn dictionary_global_field_and_generation_stay_consistent() {
    let mut reader = Reader::new("gval");
    let global = reader.runtime.global_object();
    reader.add(global, "gval", 123);
    assert_eq!(reader.read(Value::object(global)), Value::int32(123));
    let e1 = reader.entry();
    assert_eq!(e1.w1, global.index());
    assert!(reader.runtime.heap().cell_is_valid(cell(e1)));
    let gen_before = reader.runtime.heap().global_generation();
    let k = key(&mut reader.runtime, "gval");
    reader
        .runtime
        .heap_mut()
        .delete_property(global, k)
        .unwrap();
    assert_ne!(reader.runtime.heap().global_generation(), gen_before);
    assert!(!reader.runtime.heap().cell_is_valid(cell(e1)));
    assert_eq!(reader.read(Value::object(global)), Value::UNDEFINED);
    reader.add(global, "gval", 456);
    assert_eq!(reader.read(Value::object(global)), Value::int32(456));
}
