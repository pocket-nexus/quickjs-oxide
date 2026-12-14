//! Execution of `0xFFFF` `PackedStruct` and Tree-Perceus opcodes, kept out of
//! `vm::interp::run_at` so the main dispatch loop stays well below its 16 KiB
//! code-size gate and plain JavaScript benchmarks pay zero overhead.

use alloc::vec::Vec;

use super::ic::{IcEntry, IcStore, PACKED_SCHEMA_BASE};
use super::{Cx, Frame, SPAN, Throw, error, property};
use crate::bytecode::{CodeUnit, Insn, Opcode, flags};
use crate::heap::arena::{
    Arena, RC_SATURATED, RC_UNIQUE_LEAF, RC_UNIQUE_PARENT, has_unique_children_rc, is_unique_rc,
};
use crate::heap::atom::KeyKind;
use crate::heap::object::{NONE, ObjectHeader, ObjectKind};
use crate::heap::packed::PackedStore;
use crate::heap::values::ValueHeap;
use crate::runtime::Intrinsic;
use crate::shape::{PropertyFlags, STATIC_CELL, Shape};
use crate::value::Value;
use crate::vm::frame_flags;

/// Non-allocating fast path for `InitField`, kept out of `run_at` without
/// touching `unit` so `run_at` never pins `unit` across `'dispatch`.
#[inline(never)]
pub(super) fn fast_init_field(
    objects: &Arena<ObjectHeader>,
    shapes: &Arena<Shape>,
    values: &mut ValueHeap,
    packed: &PackedStore,
    regs: &mut [Value; SPAN],
    insn: Insn,
) -> bool {
    let Some(id) = regs[insn.a as usize].as_object() else {
        return false;
    };
    let val = regs[insn.b as usize];
    if val.is_heap()
        && (val.as_object().is_some_and(|_| objects.has_unique())
            || val.as_struct().is_some_and(|_| packed.has_unique())
            || val.as_string().is_some())
    {
        return false;
    }
    let header = objects.get(id.0);
    let slot = u32::from(insn.c);
    if shapes.get(header.shape.index()).width <= slot {
        return false;
    }
    values.set_at(header.slots_start + slot, val);
    true
}

/// 5-register leaf fast path for `GetPackedSlot` when the receiver is not a
/// `PackedStruct` (e.g. a `class` instance or `PlainObject` meeting a TypeScript
/// `interface`): probes [`IcStore::mega`] with zero `&mut regs` aliasing and
/// zero `PackedStore` parameter setup.
#[inline(never)]
pub(super) fn fast_get_packed_object_mega(
    objects: &Arena<ObjectHeader>,
    values: &ValueHeap,
    ics: &IcStore,
    obj: Value,
    insn: Insn,
) -> Value {
    let Some(id) = obj.as_object() else {
        return Value::EMPTY;
    };
    let Some(header) = objects.try_get(id.0) else {
        return Value::EMPTY;
    };
    let Some(slot) = ics.mega_own_slot(header.shape.0, insn.imm) else {
        return Value::EMPTY;
    };
    let Some(val) = values.try_get_at(header.slots_start.wrapping_add(slot)) else {
        return Value::EMPTY;
    };
    if (insn.c & 0x80) != 0 && val.is_heap() {
        return Value::EMPTY;
    }
    val
}

/// 4-register leaf fallback for `GetPackedSlot` when a reordered width-subtype
/// `PackedStruct` misses inline `fast_get_slot_or_empty` and hits [`IcStore::mega`].
#[inline(never)]
pub(super) fn fast_get_packed_struct_mega(
    ics: &IcStore,
    packed: &PackedStore,
    obj: Value,
    insn: Insn,
) -> Value {
    let Some(sid) = obj.as_struct() else {
        return Value::EMPTY;
    };
    let tag = PACKED_SCHEMA_BASE + u32::from(sid.schema());
    let Some(encoded) = ics.mega_own_slot(tag, insn.imm) else {
        return Value::EMPTY;
    };
    let Some(slab) = packed.slabs().get(sid.schema() as usize) else {
        return Value::EMPTY;
    };
    if !slab.is_clean() {
        return Value::EMPTY;
    }
    let val = slab.try_get_encoded_or_empty(sid.slot(), encoded);
    if (insn.c & 0x80) != 0 && val.is_heap() {
        return Value::EMPTY;
    }
    val
}

/// Non-allocating 4-register leaf fast path for `SetPackedSlot` without `&mut regs`
/// aliasing or `unit` register pressure in `run_at`.
#[inline(never)]
pub(super) fn fast_set_packed_slot(
    packed: &mut PackedStore,
    obj: Value,
    val: Value,
    insn: Insn,
) -> bool {
    packed.fast_set_slot(obj, val, insn.c, insn.key())
}

/// Fast path for `ReusePackedStruct` called directly from `rare_op` before
/// `packed_op`, avoiding `ObjectPrototype` lookup and `resolve_unit_schema`
/// on MRU-cached pure-primitive `RC_UNIQUE_LEAF` instances.
#[inline]
pub(super) fn try_fast_reuse_packed(cx: &mut Cx<'_>, frame: &Frame, insn: Insn) -> Option<Value> {
    if cfg!(feature = "perceus-stats") {
        return None;
    }
    let base = frame.base as usize;
    let cand_idx = base + insn.b as usize;
    let sid = cx.heap.vm.registers[cand_idx].as_struct()?;
    if cx.heap.packed.rc_at(sid) != Some(RC_UNIQUE_LEAF) {
        return None;
    }
    let schema_id = sid.schema();
    let dst = base + insn.a as usize;
    {
        let (packed, vm) = (&mut cx.heap.packed, &cx.heap.vm);
        let slab = packed.slab_mut_if_unit_mru(frame.unit.index(), insn.imm as u16, schema_id)?;
        if slab.has_heap_fields() || !slab.is_clean() {
            return None;
        }
        let count = slab.field_count();
        let src_vals = vm.registers.get(dst..dst + count)?;
        if !slab.try_overwrite_primitive_slot(sid.slot(), src_vals) {
            return None;
        }
    }
    let keep_unique = (insn.c & 2) == 0 || (frame.flags & frame_flags::PERCEUS_CALL) != 0;
    if !keep_unique {
        cx.heap.packed.saturate_known_leaf_rc(sid);
    }
    cx.heap.vm.registers[cand_idx] = Value::UNDEFINED;
    Some(Value::packed_struct(sid))
}

/// Executes all `PackedStruct` (`0xFFFF`) and Tree-Perceus opcodes out of line
/// from `run_at`.
#[inline(never)]
pub(super) fn packed_op(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<(), Throw> {
    let base = frame.base as usize;
    match insn.op {
        Opcode::NewPackedStruct => {
            let val = new_packed_struct(cx, frame, unit, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::ReusePackedStruct => {
            let val = reuse_packed_struct(cx, frame, unit, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::GetPackedSlot => {
            let obj = cx.heap.vm.registers[base + insn.b as usize];
            let val = match cx.heap.packed.fast_get_slot(obj, insn.c, insn.key()) {
                Some(val) => val,
                None => get_packed_slot_slow(cx, obj, insn)?,
            };
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::SetPackedSlot => {
            let obj = cx.heap.vm.registers[base + insn.a as usize];
            let val = cx.heap.vm.registers[base + insn.b as usize];
            if cx.heap.packed.fast_set_slot(obj, val, insn.c, insn.key()) {
                return Ok(());
            }
            set_packed_slot_slow(cx, unit, obj, val, insn)
        }
        Opcode::TakeUniqueSlot => {
            let val = take_unique_slot(cx, base, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::TakeUniqueElem => {
            let val = take_unique_elem(cx, base, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::ReuseArrayWith => {
            let val = reuse_array_with(cx, frame, unit, base, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::ReuseArrayOp => {
            let val = reuse_array_op(cx, frame, unit, base, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::IsUniqueFieldSpread => {
            let ok = is_unique_field_spread(cx, base, insn);
            cx.heap.vm.registers[base + insn.a as usize] = Value::bool(ok);
            Ok(())
        }
        _ => unreachable!("{} is not a packed_op", insn.op.name()),
    }
}

#[inline(never)]
fn finish_packed_alloc(
    cx: &mut Cx<'_>,
    schema_opt: Option<u16>,
    proto: crate::value::ObjectId,
    keys: &[crate::value::StringId],
    vals: &[Value],
    tracked: bool,
    has_unique_child: bool,
) -> Result<Value, Throw> {
    if let Some(schema_id) = schema_opt {
        let initial_rc = if !tracked {
            RC_SATURATED
        } else if has_unique_child {
            RC_UNIQUE_PARENT
        } else {
            RC_UNIQUE_LEAF
        };
        if let Some(sid) = cx
            .heap
            .alloc_packed_struct(schema_id, initial_rc, vals)
            .map_err(|error| error::heap_error(cx, error))?
        {
            let slab = cx.heap.packed.slab_mut(schema_id);
            let slot = sid.slot();
            for (i, &v) in vals.iter().enumerate() {
                slab.set_field(slot, i, v);
            }
            #[cfg(feature = "perceus-stats")]
            {
                cx.heap.perceus_stats.packed_allocs += 1;
            }
            return Ok(Value::packed_struct(sid));
        }
    }
    alloc_ordinary_fallback(cx, proto, keys, vals, tracked, has_unique_child)
}

/// `NewPackedStruct a, b, c, imm`: allocates a `PackedStruct` of
/// `unit.packed_schemas[imm]` initialized from `b .. b + count`. Falls back to
/// an ordinary object if any value violates the schema's field type or if the
/// schema/slot limit is reached.
#[inline(never)]
fn new_packed_struct(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<Value, Throw> {
    let desc_idx = insn.imm as u16;
    let desc = &unit.packed_schemas[desc_idx as usize];
    let count = desc.keys.len();
    let base = frame.base as usize;
    let first = base + insn.b as usize;

    let tracked = insn.c != 0
        && (!unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0);

    if !cfg!(feature = "perceus-stats") {
        let proto = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
        if let Some(schema_id) =
            cx.heap
                .packed
                .resolve_unit_schema(frame.unit.index(), desc_idx, proto, desc)
            && !cx.heap.packed.slab(schema_id).has_heap_fields()
            && (0..count).all(|i| desc.types[i].matches(cx.heap.vm.registers[first + i]))
        {
            let initial_rc = if tracked {
                RC_UNIQUE_LEAF
            } else {
                RC_SATURATED
            };
            if let Some(sid) = cx
                .heap
                .alloc_packed_struct(schema_id, initial_rc, &[])
                .map_err(|error| error::heap_error(cx, error))?
            {
                let slot = sid.slot();
                let regs = &cx.heap.vm.registers[first..first + count];
                let slab = cx.heap.packed.slab_mut(schema_id);
                for (i, &v) in regs.iter().enumerate() {
                    slab.set_field(slot, i, v);
                }
                return Ok(Value::packed_struct(sid));
            }
        }
    }

    new_packed_struct_general(cx, frame, unit, insn)
}

#[inline(never)]
fn new_packed_struct_general(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<Value, Throw> {
    let desc_idx = insn.imm as u16;
    let desc = &unit.packed_schemas[desc_idx as usize];
    let count = desc.keys.len();
    let base = frame.base as usize;
    let first = base + insn.b as usize;

    let tracked = insn.c != 0
        && (!unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0);
    let tree_mode = insn.c == 2;

    // Copy values out of registers (and clear linearly moved unique inputs if tree_mode).
    let mut vals = [Value::UNDEFINED; crate::bytecode::MAX_PACKED_FIELDS];
    let mut all_match = true;
    let mut has_unique_child = false;
    for (i, slot) in vals.iter_mut().enumerate().take(count) {
        let v = cx.heap.vm.registers[first + i];
        *slot = v;
        if tree_mode && cx.heap.is_unique_value(v) {
            cx.heap.vm.registers[first + i] = Value::UNDEFINED;
            if tracked {
                has_unique_child = true;
            } else {
                cx.heap.saturate_value_rc(v);
            }
        } else if !tracked {
            cx.heap.saturate_value_rc(v);
        }
        if !desc.types[i].matches(v) {
            all_match = false;
        }
    }

    let proto = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
    let schema_opt = if all_match {
        cx.heap
            .packed
            .resolve_unit_schema(frame.unit.index(), desc_idx, proto, desc)
    } else {
        None
    };
    finish_packed_alloc(
        cx,
        schema_opt,
        proto,
        &desc.keys,
        &vals[..count],
        tracked,
        has_unique_child,
    )
}

/// `ReusePackedStruct a, b, c, imm`: reuses dying candidate `b` in-place when
/// it is a clean unique `PackedStruct` of `schema_id` and all values at
/// `a .. a + count` match `desc.types`; otherwise drops `b` eagerly and
/// allocates a fresh `PackedStruct` (or ordinary object fallback).
#[inline(never)]
fn reuse_packed_struct(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<Value, Throw> {
    if !cfg!(feature = "perceus-stats") {
        let base = frame.base as usize;
        let cand_reg = base + insn.b as usize;
        if let Some(sid) = cx.heap.vm.registers[cand_reg].as_struct() {
            let desc_idx = insn.imm as u16;
            let desc = &unit.packed_schemas[desc_idx as usize];
            let proto = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
            let dst = base + insn.a as usize;
            let count = desc.keys.len();
            if (cand_reg < dst || cand_reg >= dst + count)
                && let Some(schema_id) =
                    cx.heap
                        .packed
                        .resolve_unit_schema(frame.unit.index(), desc_idx, proto, desc)
                && sid.schema() == schema_id
            {
                let slab = cx.heap.packed.slab(schema_id);
                if !slab.has_heap_fields()
                    && !slab.is_inflated(sid.slot())
                    && is_unique_rc(slab.rc(sid.slot()))
                    && (0..count).all(|i| desc.types[i].matches(cx.heap.vm.registers[dst + i]))
                {
                    cx.heap.vm.registers[cand_reg] = Value::UNDEFINED;
                    let keep_unique = !unit.has(flags::PERCEUS_UNIQUE)
                        || frame.flags & frame_flags::PERCEUS_CALL != 0;
                    let slot = sid.slot();
                    {
                        let regs = &cx.heap.vm.registers[dst..dst + count];
                        let slab = cx.heap.packed.slab_mut(schema_id);
                        if has_unique_children_rc(slab.rc(slot)) {
                            slab.set_unique_rc(slot);
                        }
                        for (i, &v) in regs.iter().enumerate() {
                            slab.set_field(slot, i, v);
                        }
                    }
                    if !keep_unique {
                        cx.heap.packed.saturate_rc(sid);
                    }
                    return Ok(Value::packed_struct(sid));
                }
            }
        }
    }
    reuse_packed_struct_general(cx, frame, unit, insn)
}

#[inline(never)]
fn reuse_packed_struct_general(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<Value, Throw> {
    let desc_idx = insn.imm as u16;
    let desc = &unit.packed_schemas[desc_idx as usize];
    let count = desc.keys.len();
    let base = frame.base as usize;
    let dst = base + insn.a as usize;
    let cand_reg = base + insn.b as usize;
    let candidate = cx.heap.vm.registers[cand_reg];
    cx.heap.vm.registers[cand_reg] = Value::UNDEFINED;

    let keep_unique =
        !unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0;
    let tree_mode = (insn.c & 1) != 0;

    let mut vals = [Value::UNDEFINED; crate::bytecode::MAX_PACKED_FIELDS];
    let mut all_match = true;
    let mut has_unique_child = false;
    for (i, slot) in vals.iter_mut().enumerate().take(count) {
        let v = cx.heap.vm.registers[dst + i];
        *slot = v;
        if tree_mode && cx.heap.is_unique_value(v) {
            cx.heap.vm.registers[dst + i] = Value::UNDEFINED;
            if keep_unique {
                has_unique_child = true;
            } else {
                cx.heap.saturate_value_rc(v);
            }
        } else {
            cx.heap.saturate_value_rc(v);
        }
        if !desc.types[i].matches(v) {
            all_match = false;
        }
    }

    let proto = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
    let schema_opt = if all_match {
        cx.heap
            .packed
            .resolve_unit_schema(frame.unit.index(), desc_idx, proto, desc)
    } else {
        None
    };

    if let Some(schema_id) = schema_opt
        && let Some(sid) = candidate.as_struct()
        && sid.schema() == schema_id
    {
        let old_rc = cx.heap.packed.rc(sid);
        if is_unique_rc(old_rc) && !cx.heap.packed.slab(schema_id).is_inflated(sid.slot()) {
            let slot = sid.slot();
            // Drop any old unique children still stored in `Any` fields before overwriting.
            if has_unique_children_rc(old_rc) && cx.heap.packed.slab(schema_id).has_heap_fields() {
                let mut old_children = Vec::new();
                cx.heap
                    .packed
                    .slab(schema_id)
                    .push_heap_fields(slot, &mut old_children);
                if !old_children.is_empty() {
                    cx.heap.drop_perceus_worklist(old_children);
                }
            }
            let slab = cx.heap.packed.slab_mut(schema_id);
            for (i, &v) in vals[..count].iter().enumerate() {
                slab.set_field(slot, i, v);
            }
            if !keep_unique {
                cx.heap.packed.saturate_rc(sid);
            } else {
                cx.heap.packed.set_unique_rc(sid);
                if has_unique_child {
                    cx.heap.packed.mark_unique_parent(sid);
                }
            }
            #[cfg(feature = "perceus-stats")]
            {
                cx.heap.perceus_stats.reuse_packed_hits += 1;
            }
            return Ok(Value::packed_struct(sid));
        }
    }

    // Miss path: drop `candidate` eagerly before allocating fresh (so its slab
    // slot is immediately available on the free list!).
    #[cfg(feature = "perceus-stats")]
    {
        cx.heap.perceus_stats.reuse_packed_misses += 1;
    }
    cx.heap.drop_perceus_value(candidate);
    finish_packed_alloc(
        cx,
        schema_opt,
        proto,
        &desc.keys,
        &vals[..count],
        keep_unique,
        has_unique_child,
    )
}

#[cold]
#[inline(never)]
fn alloc_ordinary_fallback(
    cx: &mut Cx<'_>,
    proto: crate::value::ObjectId,
    keys: &[crate::value::StringId],
    vals: &[Value],
    tracked: bool,
    has_unique_child: bool,
) -> Result<Value, Throw> {
    let mark = cx.heap.roots().mark();
    for &v in vals {
        cx.heap.roots().push(v);
    }
    let obj_res = cx
        .heap
        .alloc_object(ObjectKind::Ordinary, Some(proto), vals.len() as u32)
        .map_err(|error| error::heap_error(cx, error));
    let obj = match obj_res {
        Ok(o) => o,
        Err(e) => {
            cx.heap.roots().truncate(mark);
            return Err(e);
        }
    };
    cx.heap.roots().push(Value::object(obj));
    if tracked {
        cx.heap.objects.set_unique_rc(obj.index());
        if has_unique_child {
            cx.heap.objects.mark_unique_parent(obj.index());
        }
    }
    for (&key, &val) in keys.iter().zip(vals.iter()) {
        if let Err(e) = cx
            .heap
            .add_property(
                obj,
                crate::PropertyKey::atom(key),
                PropertyFlags::DEFAULT,
                val,
            )
            .map_err(|error| error::heap_error(cx, error))
        {
            cx.heap.roots().truncate(mark);
            return Err(e);
        }
    }
    cx.heap.roots().truncate(mark);
    Ok(Value::object(obj))
}

/// Slow/fallback path of `GetPackedSlot a, b, c, key` after `fast_get_slot` misses.
#[cold]
#[inline(never)]
fn get_packed_slot_slow(cx: &mut Cx<'_>, obj: Value, insn: Insn) -> Result<Value, Throw> {
    let slot = (insn.c & 0x7f) as usize;
    let key = insn.key();
    if insn.c == 0xff
        && let Some(arr_id) = obj.as_object()
        && cx.heap.objects.get(arr_id.index()).kind == ObjectKind::Array
        && matches!(key.kind(), KeyKind::String(atom) if atom == cx.realm.names.length)
    {
        let len = cx.heap.objects.get(arr_id.index()).payload;
        return Ok(if len <= i32::MAX as u32 {
            Value::int32(len as i32)
        } else {
            Value::number(len as f64)
        });
    }
    if let Some(sid) = obj.as_struct() {
        let slab = cx.heap.packed.slab(sid.schema());
        if !slab.is_inflated(sid.slot())
            && let KeyKind::String(atom) = key.kind()
        {
            let found = if slot < slab.field_count() && slab.key(slot) == atom {
                Some(slot)
            } else {
                slab.lookup_key(atom)
            };
            if let Some(idx) = found {
                let val = slab.get_field(sid.slot(), idx);
                let ty = slab.field_type(idx);
                let encoded = slab.encoded_ic_field(idx);
                cx.heap.ics.record_mega(
                    key.raw(),
                    IcEntry {
                        w0: PACKED_SCHEMA_BASE + u32::from(sid.schema()),
                        w1: NONE,
                        w2: encoded,
                        w3: NONE,
                    },
                );
                if (insn.c & 0x80) != 0 && ty == crate::heap::packed::PackedFieldType::Any {
                    cx.heap.saturate_value_rc(val);
                }
                return Ok(val);
            }
        }
    } else if let Some(id) = obj.as_object()
        && !matches!(key.kind(), KeyKind::Index(_))
    {
        let header = *cx.heap.objects.get(id.index());
        if header.kind == ObjectKind::Ordinary
            && !cx.heap.is_dictionary(id)
            && let Some((prop_slot, prop_flags)) = cx.heap.lookup_own(id, key)
            && !prop_flags.has(PropertyFlags::ACCESSOR | PropertyFlags::AUTOINIT)
        {
            let val = cx.heap.get_slot(id, prop_slot);
            cx.heap.ics.record_mega(
                key.raw(),
                IcEntry {
                    w0: header.shape.index(),
                    w1: NONE,
                    w2: prop_slot,
                    w3: STATIC_CELL.index(),
                },
            );
            if (insn.c & 0x80) != 0 {
                cx.heap.saturate_value_rc(val);
            }
            return Ok(val);
        }
    }
    let val = property::get(cx, obj, key)?;
    if (insn.c & 0x80) != 0 {
        cx.heap.saturate_value_rc(val);
    }
    Ok(val)
}

/// Checks `IsUniqueFieldSpread a, b, c, key`: returns `true` only when `b`
/// passes `is_unique_spread` AND its own plain-data field `key` (hint slot `c`)
/// also passes `is_unique_spread`, without calling getters or mutating `b`.
fn is_unique_field_spread(cx: &Cx<'_>, base: usize, insn: Insn) -> bool {
    let parent = cx.heap.vm.registers[base + insn.b as usize];
    if !super::interp::is_unique_spread_value(cx, parent) {
        return false;
    }
    let key = insn.key();
    let child = if let Some(sid) = parent.as_struct() {
        let slab = cx.heap.packed.slab(sid.schema());
        let slot_idx = if (insn.c as usize) < slab.field_count()
            && matches!(key.kind(), KeyKind::String(atom) if slab.key(insn.c as usize) == atom)
        {
            Some(insn.c as usize)
        } else if let KeyKind::String(atom) = key.kind() {
            slab.lookup_key(atom)
        } else {
            None
        };
        let Some(idx) = slot_idx else {
            return false;
        };
        slab.get_field(sid.slot(), idx)
    } else if let Some(id) = parent.as_object() {
        let header = *cx.heap.objects.get(id.index());
        let Some((slot, flags)) = cx.heap.shape_lookup(header.shape, key) else {
            return false;
        };
        if flags != PropertyFlags::DEFAULT {
            return false;
        }
        cx.heap.get_slot(id, slot)
    } else {
        return false;
    };
    super::interp::is_unique_spread_value(cx, child)
}

/// Slow/fallback path of `SetPackedSlot a, b, c, key` after `fast_set_slot` misses.
#[cold]
#[inline(never)]
fn set_packed_slot_slow(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    obj: Value,
    value: Value,
    insn: Insn,
) -> Result<(), Throw> {
    let slot = (insn.c & 0x7f) as usize;
    let key = insn.key();
    if let Some(sid) = obj.as_struct() {
        let slab = cx.heap.packed.slab(sid.schema());
        if !slab.is_inflated(sid.slot())
            && slot < slab.field_count()
            && matches!(key.kind(), KeyKind::String(atom) if slab.key(slot) == atom)
            && slab.field_type(slot).matches(value)
        {
            if !cx.heap.packed.is_unique(sid) {
                cx.heap.saturate_value_rc(value);
            } else if cx.heap.is_unique_value(value) {
                cx.heap.packed.mark_unique_parent(sid);
            }
            let old = cx
                .heap
                .packed
                .slab(sid.schema())
                .get_field(sid.slot(), slot);
            cx.heap
                .packed
                .slab_mut(sid.schema())
                .set_field(sid.slot(), slot, value);
            if cx.heap.is_unique_value(old) {
                cx.heap.drop_perceus_value(old);
            }
            return Ok(());
        }
    }
    property::set(cx, obj, key, value, unit.has(flags::STRICT))
}

/// `TakeUniqueSlot a, b, c, key`: Tree-Perceus linear child projection.
///
/// - When `b` is a uniquely-owned (`rc == 1/0x81`) clean `PackedStruct` or
///   ordinary pure-data object, reads `child` from `slot`/`key` and clears that
///   slot to `Value::UNDEFINED` (conserving ownership so `rc(child)` stays `1`
///   with zero RC ops!).
/// - When `b` is shared (`rc == 255`), inflated, or exotic, performs a normal
///   non-mutating `property::get` and saturates the result (`rc == 255`),
///   preserving `MaybeUnique` / `UniqueParent` soundness unconditionally.
fn take_unique_slot(cx: &mut Cx<'_>, base: usize, insn: Insn) -> Result<Value, Throw> {
    let parent = cx.heap.vm.registers[base + insn.b as usize];
    let key = insn.key();

    if let Some(sid) = parent.as_struct()
        && is_unique_rc(cx.heap.packed.rc(sid))
        && !cx.heap.packed.slab(sid.schema()).is_inflated(sid.slot())
    {
        let slab = cx.heap.packed.slab(sid.schema());
        let slot_idx = if (insn.c as usize) < slab.field_count()
            && matches!(key.kind(), KeyKind::String(atom) if slab.key(insn.c as usize) == atom)
        {
            Some(insn.c as usize)
        } else if let KeyKind::String(atom) = key.kind() {
            slab.lookup_key(atom)
        } else {
            None
        };
        if let Some(idx) = slot_idx {
            let child = slab.get_field(sid.slot(), idx);
            if slab.field_type(idx) == crate::heap::packed::PackedFieldType::Any {
                cx.heap
                    .packed
                    .slab_mut(sid.schema())
                    .set_field(sid.slot(), idx, Value::UNDEFINED);
            }
            return Ok(child);
        }
    } else if let Some(id) = parent.as_object() {
        let idx = id.index();
        if is_unique_rc(cx.heap.objects.rc(idx)) {
            let header = *cx.heap.objects.get(idx);
            if header.kind == ObjectKind::Ordinary
                && header.flags == crate::heap::object::flags::EXTENSIBLE
                && header.elements().len == 0
                && let Some((slot, flags)) = cx.heap.shape_lookup(header.shape, key)
                && flags == PropertyFlags::DEFAULT
            {
                let child = cx.heap.get_slot(id, slot);
                cx.heap.set_slot(id, slot, Value::UNDEFINED);
                return Ok(child);
            }
        }
    }

    // Shared (`rc == 255`) or fallback path: non-mutating read, saturated result.
    let val = property::get(cx, parent, key)?;
    cx.heap.saturate_value_rc(val);
    Ok(val)
}

#[inline]
fn exact_i32_index(val: Value) -> Option<i32> {
    if let Some(i) = val.as_int32() {
        return Some(i);
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f >= (i32::MIN as f64)
        && f <= (i32::MAX as f64)
    {
        let trunc = f as i32;
        if (trunc as f64) == f {
            return Some(trunc);
        }
    }
    None
}

fn is_intrinsic_array_method(
    cx: &Cx<'_>,
    array_proto: crate::value::ObjectId,
    name: &[u8],
    expected: crate::builtins::Native,
) -> bool {
    use crate::builtins::Native;
    let hash = crate::heap::string::content_hash(name.iter().map(|&b| u16::from(b)));
    let Some(atom) = cx.heap.atoms.find_one_byte(&cx.heap.strings, name, hash) else {
        return false;
    };
    let proto_shape = cx.heap.objects.get(array_proto.index()).shape;
    let Some((slot, pflags)) = cx
        .heap
        .shape_lookup(proto_shape, crate::PropertyKey::atom(atom))
    else {
        return false;
    };
    if pflags.has(PropertyFlags::ACCESSOR | PropertyFlags::AUTOINIT) {
        return false;
    }
    let fn_val = cx.heap.get_slot(array_proto, slot);
    let Some(fn_obj) = fn_val.as_object() else {
        return false;
    };
    if cx.heap.object_kind(fn_obj) != ObjectKind::Function {
        return false;
    }
    let rec = cx.heap.function_record(fn_obj);
    rec.bytecode == NONE && Native::from_index(rec.native) == Some(expected)
}

#[inline]
fn is_intrinsic_array_with(cx: &Cx<'_>, array_proto: crate::value::ObjectId) -> bool {
    is_intrinsic_array_method(cx, array_proto, b"with", crate::builtins::Native::ArrayWith)
}

#[inline]
fn clamp_relative_index(raw_idx: i32, len: u32) -> u32 {
    if raw_idx < 0 {
        (i64::from(len) + i64::from(raw_idx)).max(0) as u32
    } else {
        (raw_idx as u32).min(len)
    }
}

/// `TakeUniqueElem a, b, c`: Tree-Perceus linear array element projection.
fn take_unique_elem(cx: &mut Cx<'_>, base: usize, insn: Insn) -> Result<Value, Throw> {
    let arr_val = cx.heap.vm.registers[base + insn.b as usize];
    let idx_val = cx.heap.vm.registers[base + insn.c as usize];

    if let Some(arr_id) = arr_val.as_object()
        && let Some(idx) = exact_i32_index(idx_val)
        && idx >= 0
    {
        let obj_idx = arr_id.index();
        let array_proto = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
        let array_root_shape = cx.heap.root_shape(Some(array_proto), ObjectKind::Array);
        if is_unique_rc(cx.heap.objects.rc(obj_idx))
            && cx.heap.holes_writable()
            && !cx.heap.holey.contains(&obj_idx)
        {
            let header = *cx.heap.objects.get(obj_idx);
            let len = header.payload;
            let u = idx as u32;
            let elements = header.elements();
            if header.kind == ObjectKind::Array
                && header.flags == crate::heap::object::flags::EXTENSIBLE
                && header.shape == array_root_shape
                && header.slots().len == 0
                && len <= elements.len
                && u < len
                && is_intrinsic_array_with(cx, array_proto)
            {
                let elem = cx.heap.values.get(elements, u);
                if !elem.is_empty() {
                    cx.heap.values.set(elements, u, Value::UNDEFINED);
                    return Ok(elem);
                }
            }
        }
    }

    cx.heap.saturate_value_rc(arr_val);
    let val = property::get_computed(cx, arr_val, idx_val)?;
    cx.heap.saturate_value_rc(val);
    Ok(val)
}

/// `ReuseArrayWith a, b, c`: Perceus in-place `Array.prototype.with(c, a)` on
/// candidate `b` (`b = undefined`), writing the resulting array into `a`.
fn reuse_array_with(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    base: usize,
    insn: Insn,
) -> Result<Value, Throw> {
    let val_reg = base + insn.a as usize;
    let cand_reg = base + insn.b as usize;
    let idx_val = cx.heap.vm.registers[base + insn.c as usize];
    let val = cx.heap.vm.registers[val_reg];
    let candidate = cx.heap.vm.registers[cand_reg];
    cx.heap.vm.registers[cand_reg] = Value::UNDEFINED;
    cx.heap.vm.registers[val_reg] = Value::UNDEFINED;

    let keep_unique =
        !unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0;
    if !keep_unique {
        cx.heap.saturate_value_rc(val);
    }

    if let Some(arr_id) = candidate.as_object()
        && let Some(raw_idx) = exact_i32_index(idx_val)
    {
        let array_proto = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
        let array_root_shape = cx.heap.root_shape(Some(array_proto), ObjectKind::Array);
        let obj_idx = arr_id.index();
        let header = *cx.heap.objects.get(obj_idx);
        let len = header.payload;
        let elements = header.elements();
        if header.kind == ObjectKind::Array
            && header.flags == crate::heap::object::flags::EXTENSIBLE
            && header.shape == array_root_shape
            && header.slots().len == 0
            && len <= elements.len
            && cx.heap.holes_writable()
            && is_intrinsic_array_with(cx, array_proto)
        {
            let actual_i64 = if raw_idx >= 0 {
                i64::from(raw_idx)
            } else {
                i64::from(len) + i64::from(raw_idx)
            };
            if actual_i64 < 0 || actual_i64 >= i64::from(len) {
                cx.heap.drop_perceus_value(candidate);
                cx.heap.drop_perceus_value(val);
                return Err(error::range_error(cx, "invalid array index"));
            }
            let actual = actual_i64 as u32;
            let is_uniq = is_unique_rc(cx.heap.objects.rc(obj_idx));
            if is_uniq && !cx.heap.holey.contains(&obj_idx) {
                let old = cx.heap.values.get(elements, actual);
                cx.heap.values.set(elements, actual, val);
                if cx.heap.is_unique_value(old) {
                    cx.heap.drop_perceus_value(old);
                }
                if !keep_unique {
                    cx.heap.saturate_value_rc(Value::object(arr_id));
                } else if cx.heap.is_unique_value(val) {
                    cx.heap.objects.mark_unique_parent(obj_idx);
                }
                #[cfg(feature = "perceus-stats")]
                {
                    cx.heap.perceus_stats.reuse_spread_hits += 1;
                }
                return Ok(Value::object(arr_id));
            }
            if !is_uniq {
                // Shared dense `Array`: allocate fresh array of `len` and copy elements.
                let mark = cx.heap.roots().mark();
                cx.heap.roots().push(candidate);
                cx.heap.roots().push(val);
                let alloc_res = cx.heap.alloc_array(Some(array_proto), len);
                cx.heap.roots().truncate(mark);
                let new_arr = match alloc_res {
                    Ok(a) => a,
                    Err(e) => {
                        cx.heap.drop_perceus_value(val);
                        return Err(error::heap_error(cx, e));
                    }
                };
                let src_elems = cx.heap.objects.get(obj_idx).elements();
                let dst_elems = cx.heap.objects.get(new_arr.index()).elements();
                for i in 0..len {
                    let item = if i == actual {
                        val
                    } else {
                        let e = cx.heap.values.get(src_elems, i);
                        if e.is_empty() { Value::UNDEFINED } else { e }
                    };
                    cx.heap.values.set(dst_elems, i, item);
                }
                cx.heap.set_array_length(new_arr, len);
                if keep_unique {
                    cx.heap.objects.set_unique_rc(new_arr.index());
                    if cx.heap.is_unique_value(val) {
                        cx.heap.objects.mark_unique_parent(new_arr.index());
                    }
                }
                return Ok(Value::object(new_arr));
            }
        }
    }

    // Slow fallback: saturate `candidate` and `val`, invoke `candidate.with(idx_val, val)`.
    #[cfg(feature = "perceus-stats")]
    {
        cx.heap.perceus_stats.reuse_spread_misses += 1;
    }
    cx.heap.saturate_value_rc(candidate);
    cx.heap.saturate_value_rc(val);
    let mark = cx.heap.roots().mark();
    cx.heap.roots().push(candidate);
    cx.heap.roots().push(idx_val);
    cx.heap.roots().push(val);
    let res = (|| -> Result<Value, Throw> {
        let with_atom = cx
            .heap
            .intern("with")
            .map_err(|e| error::heap_error(cx, e))?;
        let method = property::get(cx, candidate, crate::PropertyKey::atom(with_atom))?;
        cx.heap.roots().push(method);
        let out = super::call(cx, method, candidate, &[idx_val, val])?;
        cx.heap.saturate_value_rc(out);
        Ok(out)
    })();
    cx.heap.roots().truncate(mark);
    res
}

fn call_method_fallback(
    cx: &mut Cx<'_>,
    receiver: Value,
    name: &str,
    args: &[Value],
) -> Result<Value, Throw> {
    let mark = cx.heap.roots().mark();
    cx.heap.roots().push(receiver);
    for &arg in args {
        cx.heap.roots().push(arg);
    }
    let res = (|| -> Result<Value, Throw> {
        let atom = cx.heap.intern(name).map_err(|e| error::heap_error(cx, e))?;
        let method = property::get(cx, receiver, crate::PropertyKey::atom(atom))?;
        cx.heap.roots().push(method);
        let out = super::call(cx, method, receiver, args)?;
        cx.heap.saturate_value_rc(out);
        Ok(out)
    })();
    cx.heap.roots().truncate(mark);
    res
}

#[inline]
fn clean_plain_array(
    cx: &mut Cx<'_>,
    candidate: Value,
) -> Option<(
    crate::value::ObjectId,
    crate::value::ObjectId,
    u32,
    crate::heap::values::Range,
)> {
    let arr_id = candidate.as_object()?;
    let array_proto = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
    let array_root_shape = cx.heap.root_shape(Some(array_proto), ObjectKind::Array);
    let header = *cx.heap.objects.get(arr_id.index());
    let len = header.payload;
    let elements = header.elements();
    if header.kind == ObjectKind::Array
        && header.flags == crate::heap::object::flags::EXTENSIBLE
        && header.shape == array_root_shape
        && header.slots().len == 0
        && len <= elements.len
        && cx.heap.holes_writable()
    {
        Some((arr_id, array_proto, len, elements))
    } else {
        None
    }
}

/// `ReuseArrayOp a, b, c, imm`: Perceus in-place linear array operation
/// (`PUSH`, `POP`, `INSERT`, `REMOVE_AT`, `SWAP`, `TRUNCATE`).
#[inline(never)]
fn reuse_array_op(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    base: usize,
    insn: Insn,
) -> Result<Value, Throw> {
    use crate::builtins::Native;
    use crate::bytecode::array_op;

    let a_reg = base + insn.a as usize;
    let cand_reg = base + insn.b as usize;
    let c_val = cx.heap.vm.registers[base + insn.c as usize];
    let a_val = cx.heap.vm.registers[a_reg];
    let candidate = cx.heap.vm.registers[cand_reg];
    cx.heap.vm.registers[cand_reg] = Value::UNDEFINED;
    if matches!(insn.imm, array_op::PUSH | array_op::INSERT) {
        cx.heap.vm.registers[a_reg] = Value::UNDEFINED;
    }

    let keep_unique =
        !unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0;

    match insn.imm {
        array_op::PUSH => {
            let val = a_val;
            if !keep_unique {
                cx.heap.saturate_value_rc(val);
            }
            if let Some((arr_id, array_proto, len, _)) = clean_plain_array(cx, candidate)
                && super::iter::array_iteration_pristine(cx)
            {
                let obj_idx = arr_id.index();
                if len >= i32::MAX as u32 {
                    cx.heap.drop_perceus_value(candidate);
                    cx.heap.drop_perceus_value(val);
                    return Err(error::range_error(cx, "invalid array length"));
                }
                let is_uniq = is_unique_rc(cx.heap.objects.rc(obj_idx));
                if is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let elems = match cx.heap.ensure_element_capacity(arr_id, len + 1, val) {
                        Ok(r) => r,
                        Err(e) => {
                            cx.heap.drop_perceus_value(candidate);
                            cx.heap.drop_perceus_value(val);
                            return Err(error::heap_error(cx, e));
                        }
                    };
                    cx.heap.values.set(elems, len, val);
                    cx.heap.objects.get_mut(obj_idx).payload = len + 1;
                    if !keep_unique {
                        cx.heap.saturate_value_rc(Value::object(arr_id));
                    } else if cx.heap.is_unique_value(val) {
                        cx.heap.objects.mark_unique_parent(obj_idx);
                    }
                    #[cfg(feature = "perceus-stats")]
                    {
                        cx.heap.perceus_stats.reuse_spread_hits += 1;
                    }
                    return Ok(Value::object(arr_id));
                }
                if !is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mark = cx.heap.roots().mark();
                    cx.heap.roots().push(candidate);
                    cx.heap.roots().push(val);
                    let alloc_res = cx.heap.alloc_array(Some(array_proto), len + 1);
                    cx.heap.roots().truncate(mark);
                    let new_arr = match alloc_res {
                        Ok(a) => a,
                        Err(e) => {
                            cx.heap.drop_perceus_value(val);
                            return Err(error::heap_error(cx, e));
                        }
                    };
                    let src_elems = cx.heap.objects.get(obj_idx).elements();
                    let dst_elems = cx.heap.objects.get(new_arr.index()).elements();
                    for i in 0..len {
                        let e = cx.heap.values.get(src_elems, i);
                        cx.heap.values.set(
                            dst_elems,
                            i,
                            if e.is_empty() { Value::UNDEFINED } else { e },
                        );
                    }
                    cx.heap.values.set(dst_elems, len, val);
                    cx.heap.set_array_length(new_arr, len + 1);
                    if keep_unique {
                        cx.heap.objects.set_unique_rc(new_arr.index());
                        if cx.heap.is_unique_value(val) {
                            cx.heap.objects.mark_unique_parent(new_arr.index());
                        }
                    }
                    return Ok(Value::object(new_arr));
                }
            }
            cx.heap.saturate_value_rc(candidate);
            cx.heap.saturate_value_rc(val);
            let array_proto = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
            let mark = cx.heap.roots().mark();
            cx.heap.roots().push(candidate);
            cx.heap.roots().push(val);
            let res = (|| -> Result<Value, Throw> {
                let out = cx
                    .heap
                    .alloc_array(Some(array_proto), 0)
                    .map_err(|e| error::heap_error(cx, e))?;
                let out_val = Value::object(out);
                cx.heap.roots().push(out_val);
                let next_idx =
                    super::arguments::append_spread(cx, out_val, Value::int32(0), candidate)?;
                let idx = next_idx.as_int32().expect("spread index") as u32;
                cx.heap
                    .set_element(out, idx, val)
                    .map_err(|e| error::heap_error(cx, e))?;
                Ok(out_val)
            })();
            cx.heap.roots().truncate(mark);
            res
        }

        array_op::POP => {
            if let Some((arr_id, array_proto, len, elements)) = clean_plain_array(cx, candidate)
                && is_intrinsic_array_method(cx, array_proto, b"slice", Native::ArraySlice)
            {
                let obj_idx = arr_id.index();
                let new_len = len.saturating_sub(1);
                let is_uniq = is_unique_rc(cx.heap.objects.rc(obj_idx));
                if is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let removed = if new_len < len {
                        cx.heap.values.get(elements, new_len)
                    } else {
                        Value::UNDEFINED
                    };
                    cx.heap.set_array_length(arr_id, new_len);
                    if cx.heap.is_unique_value(removed) {
                        cx.heap.drop_perceus_value(removed);
                    }
                    if !keep_unique {
                        cx.heap.saturate_value_rc(Value::object(arr_id));
                    }
                    #[cfg(feature = "perceus-stats")]
                    {
                        cx.heap.perceus_stats.reuse_spread_hits += 1;
                    }
                    return Ok(Value::object(arr_id));
                }
                if !is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mark = cx.heap.roots().mark();
                    cx.heap.roots().push(candidate);
                    let alloc_res = cx.heap.alloc_array(Some(array_proto), new_len);
                    cx.heap.roots().truncate(mark);
                    let new_arr = alloc_res.map_err(|e| error::heap_error(cx, e))?;
                    let src_elems = cx.heap.objects.get(obj_idx).elements();
                    let dst_elems = cx.heap.objects.get(new_arr.index()).elements();
                    for i in 0..new_len {
                        let e = cx.heap.values.get(src_elems, i);
                        cx.heap.values.set(
                            dst_elems,
                            i,
                            if e.is_empty() { Value::UNDEFINED } else { e },
                        );
                    }
                    cx.heap.set_array_length(new_arr, new_len);
                    if keep_unique {
                        cx.heap.objects.set_unique_rc(new_arr.index());
                    }
                    return Ok(Value::object(new_arr));
                }
            }
            cx.heap.saturate_value_rc(candidate);
            call_method_fallback(cx, candidate, "slice", &[Value::int32(0), Value::int32(-1)])
        }

        array_op::INSERT => {
            let val = a_val;
            let idx_val = c_val;
            if !keep_unique {
                cx.heap.saturate_value_rc(val);
            }
            if let Some((arr_id, array_proto, len, _)) = clean_plain_array(cx, candidate)
                && let Some(raw_idx) = exact_i32_index(idx_val)
                && is_intrinsic_array_method(cx, array_proto, b"toSpliced", Native::ArrayToSpliced)
            {
                let obj_idx = arr_id.index();
                if len >= i32::MAX as u32 {
                    cx.heap.drop_perceus_value(candidate);
                    cx.heap.drop_perceus_value(val);
                    return Err(error::range_error(cx, "invalid array length"));
                }
                let actual = clamp_relative_index(raw_idx, len);
                let is_uniq = is_unique_rc(cx.heap.objects.rc(obj_idx));
                if is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let elems = match cx.heap.ensure_element_capacity(arr_id, len + 1, val) {
                        Ok(r) => r,
                        Err(e) => {
                            cx.heap.drop_perceus_value(candidate);
                            cx.heap.drop_perceus_value(val);
                            return Err(error::heap_error(cx, e));
                        }
                    };
                    {
                        let slice = cx.heap.values.slice_mut(elems);
                        if actual < len {
                            slice.copy_within(actual as usize..len as usize, actual as usize + 1);
                        }
                        slice[actual as usize] = val;
                    }
                    cx.heap.objects.get_mut(obj_idx).payload = len + 1;
                    if !keep_unique {
                        cx.heap.saturate_value_rc(Value::object(arr_id));
                    } else if cx.heap.is_unique_value(val) {
                        cx.heap.objects.mark_unique_parent(obj_idx);
                    }
                    #[cfg(feature = "perceus-stats")]
                    {
                        cx.heap.perceus_stats.reuse_spread_hits += 1;
                    }
                    return Ok(Value::object(arr_id));
                }
                if !is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mark = cx.heap.roots().mark();
                    cx.heap.roots().push(candidate);
                    cx.heap.roots().push(val);
                    let alloc_res = cx.heap.alloc_array(Some(array_proto), len + 1);
                    cx.heap.roots().truncate(mark);
                    let new_arr = match alloc_res {
                        Ok(a) => a,
                        Err(e) => {
                            cx.heap.drop_perceus_value(val);
                            return Err(error::heap_error(cx, e));
                        }
                    };
                    let src_elems = cx.heap.objects.get(obj_idx).elements();
                    let dst_elems = cx.heap.objects.get(new_arr.index()).elements();
                    for i in 0..actual {
                        let e = cx.heap.values.get(src_elems, i);
                        cx.heap.values.set(
                            dst_elems,
                            i,
                            if e.is_empty() { Value::UNDEFINED } else { e },
                        );
                    }
                    cx.heap.values.set(dst_elems, actual, val);
                    for i in actual..len {
                        let e = cx.heap.values.get(src_elems, i);
                        cx.heap.values.set(
                            dst_elems,
                            i + 1,
                            if e.is_empty() { Value::UNDEFINED } else { e },
                        );
                    }
                    cx.heap.set_array_length(new_arr, len + 1);
                    if keep_unique {
                        cx.heap.objects.set_unique_rc(new_arr.index());
                        if cx.heap.is_unique_value(val) {
                            cx.heap.objects.mark_unique_parent(new_arr.index());
                        }
                    }
                    return Ok(Value::object(new_arr));
                }
            }
            cx.heap.saturate_value_rc(candidate);
            cx.heap.saturate_value_rc(val);
            call_method_fallback(cx, candidate, "toSpliced", &[idx_val, Value::int32(0), val])
        }

        array_op::REMOVE_AT => {
            let idx_val = c_val;
            if let Some((arr_id, array_proto, len, elements)) = clean_plain_array(cx, candidate)
                && let Some(raw_idx) = exact_i32_index(idx_val)
                && is_intrinsic_array_method(cx, array_proto, b"toSpliced", Native::ArrayToSpliced)
            {
                let obj_idx = arr_id.index();
                let actual = clamp_relative_index(raw_idx, len);
                let new_len = if actual < len { len - 1 } else { len };
                let is_uniq = is_unique_rc(cx.heap.objects.rc(obj_idx));
                if is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mut removed = Value::UNDEFINED;
                    if actual < len {
                        removed = cx.heap.values.get(elements, actual);
                        if actual + 1 < len {
                            cx.heap
                                .values
                                .slice_mut(elements)
                                .copy_within(actual as usize + 1..len as usize, actual as usize);
                        }
                        cx.heap.set_array_length(arr_id, new_len);
                    }
                    if cx.heap.is_unique_value(removed) {
                        cx.heap.drop_perceus_value(removed);
                    }
                    if !keep_unique {
                        cx.heap.saturate_value_rc(Value::object(arr_id));
                    }
                    #[cfg(feature = "perceus-stats")]
                    {
                        cx.heap.perceus_stats.reuse_spread_hits += 1;
                    }
                    return Ok(Value::object(arr_id));
                }
                if !is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mark = cx.heap.roots().mark();
                    cx.heap.roots().push(candidate);
                    let alloc_res = cx.heap.alloc_array(Some(array_proto), new_len);
                    cx.heap.roots().truncate(mark);
                    let new_arr = alloc_res.map_err(|e| error::heap_error(cx, e))?;
                    let src_elems = cx.heap.objects.get(obj_idx).elements();
                    let dst_elems = cx.heap.objects.get(new_arr.index()).elements();
                    let head = actual.min(len);
                    for i in 0..head {
                        let e = cx.heap.values.get(src_elems, i);
                        cx.heap.values.set(
                            dst_elems,
                            i,
                            if e.is_empty() { Value::UNDEFINED } else { e },
                        );
                    }
                    if actual < len {
                        for i in (actual + 1)..len {
                            let e = cx.heap.values.get(src_elems, i);
                            cx.heap.values.set(
                                dst_elems,
                                i - 1,
                                if e.is_empty() { Value::UNDEFINED } else { e },
                            );
                        }
                    }
                    cx.heap.set_array_length(new_arr, new_len);
                    if keep_unique {
                        cx.heap.objects.set_unique_rc(new_arr.index());
                    }
                    return Ok(Value::object(new_arr));
                }
            }
            cx.heap.saturate_value_rc(candidate);
            call_method_fallback(cx, candidate, "toSpliced", &[idx_val, Value::int32(1)])
        }

        array_op::SWAP => {
            let i_val = c_val;
            let j_val = a_val;
            if let Some((arr_id, array_proto, len, elements)) = clean_plain_array(cx, candidate)
                && let (Some(raw_i), Some(raw_j)) = (exact_i32_index(i_val), exact_i32_index(j_val))
                && raw_i >= 0
                && raw_j >= 0
                && (raw_i as u32) < len
                && (raw_j as u32) < len
                && is_intrinsic_array_with(cx, array_proto)
            {
                let obj_idx = arr_id.index();
                let (ui, uj) = (raw_i as u32, raw_j as u32);
                let is_uniq = is_unique_rc(cx.heap.objects.rc(obj_idx));
                if is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    if ui != uj {
                        cx.heap
                            .values
                            .slice_mut(elements)
                            .swap(ui as usize, uj as usize);
                    }
                    if !keep_unique {
                        cx.heap.saturate_value_rc(Value::object(arr_id));
                    }
                    #[cfg(feature = "perceus-stats")]
                    {
                        cx.heap.perceus_stats.reuse_spread_hits += 1;
                    }
                    return Ok(Value::object(arr_id));
                }
                if !is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mark = cx.heap.roots().mark();
                    cx.heap.roots().push(candidate);
                    let alloc_res = cx.heap.alloc_array(Some(array_proto), len);
                    cx.heap.roots().truncate(mark);
                    let new_arr = alloc_res.map_err(|e| error::heap_error(cx, e))?;
                    let src_elems = cx.heap.objects.get(obj_idx).elements();
                    let dst_elems = cx.heap.objects.get(new_arr.index()).elements();
                    for k in 0..len {
                        let src_k = if k == ui {
                            uj
                        } else if k == uj {
                            ui
                        } else {
                            k
                        };
                        let e = cx.heap.values.get(src_elems, src_k);
                        cx.heap.values.set(
                            dst_elems,
                            k,
                            if e.is_empty() { Value::UNDEFINED } else { e },
                        );
                    }
                    cx.heap.set_array_length(new_arr, len);
                    if keep_unique {
                        cx.heap.objects.set_unique_rc(new_arr.index());
                    }
                    return Ok(Value::object(new_arr));
                }
            }
            cx.heap.saturate_value_rc(candidate);
            let mark = cx.heap.roots().mark();
            cx.heap.roots().push(candidate);
            cx.heap.roots().push(i_val);
            cx.heap.roots().push(j_val);
            let res = (|| -> Result<Value, Throw> {
                let with_atom = cx
                    .heap
                    .intern("with")
                    .map_err(|e| error::heap_error(cx, e))?;
                let with_key = crate::PropertyKey::atom(with_atom);
                let first_with = property::get(cx, candidate, with_key)?;
                cx.heap.roots().push(first_with);
                let vj = property::get_computed(cx, candidate, j_val)?;
                cx.heap.saturate_value_rc(vj);
                cx.heap.roots().push(vj);
                let mid = super::call(cx, first_with, candidate, &[i_val, vj])?;
                cx.heap.saturate_value_rc(mid);
                cx.heap.roots().push(mid);
                let second_with = property::get(cx, mid, with_key)?;
                cx.heap.roots().push(second_with);
                let vi = property::get_computed(cx, candidate, i_val)?;
                cx.heap.saturate_value_rc(vi);
                cx.heap.roots().push(vi);
                let out = super::call(cx, second_with, mid, &[j_val, vi])?;
                cx.heap.saturate_value_rc(out);
                Ok(out)
            })();
            cx.heap.roots().truncate(mark);
            res
        }

        array_op::TRUNCATE => {
            let end_val = c_val;
            if let Some((arr_id, array_proto, len, elements)) = clean_plain_array(cx, candidate)
                && (end_val.is_undefined() || exact_i32_index(end_val).is_some())
                && is_intrinsic_array_method(cx, array_proto, b"slice", Native::ArraySlice)
            {
                let obj_idx = arr_id.index();
                let new_len = match exact_i32_index(end_val) {
                    Some(raw) => clamp_relative_index(raw, len),
                    None => len,
                };
                let is_uniq = is_unique_rc(cx.heap.objects.rc(obj_idx));
                if is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mut to_drop = Vec::new();
                    for k in new_len..len {
                        let old = cx.heap.values.get(elements, k);
                        if cx.heap.is_unique_value(old) {
                            to_drop.push(old);
                        }
                    }
                    cx.heap.set_array_length(arr_id, new_len);
                    if !to_drop.is_empty() {
                        cx.heap.drop_perceus_worklist(to_drop);
                    }
                    if !keep_unique {
                        cx.heap.saturate_value_rc(Value::object(arr_id));
                    }
                    #[cfg(feature = "perceus-stats")]
                    {
                        cx.heap.perceus_stats.reuse_spread_hits += 1;
                    }
                    return Ok(Value::object(arr_id));
                }
                if !is_uniq && !cx.heap.holey.contains(&obj_idx) {
                    let mark = cx.heap.roots().mark();
                    cx.heap.roots().push(candidate);
                    let alloc_res = cx.heap.alloc_array(Some(array_proto), new_len);
                    cx.heap.roots().truncate(mark);
                    let new_arr = alloc_res.map_err(|e| error::heap_error(cx, e))?;
                    let src_elems = cx.heap.objects.get(obj_idx).elements();
                    let dst_elems = cx.heap.objects.get(new_arr.index()).elements();
                    for i in 0..new_len {
                        let e = cx.heap.values.get(src_elems, i);
                        cx.heap.values.set(
                            dst_elems,
                            i,
                            if e.is_empty() { Value::UNDEFINED } else { e },
                        );
                    }
                    cx.heap.set_array_length(new_arr, new_len);
                    if keep_unique {
                        cx.heap.objects.set_unique_rc(new_arr.index());
                    }
                    return Ok(Value::object(new_arr));
                }
            }
            cx.heap.saturate_value_rc(candidate);
            call_method_fallback(cx, candidate, "slice", &[Value::int32(0), end_val])
        }

        _ => unreachable!("unknown array_op {}", insn.imm),
    }
}
