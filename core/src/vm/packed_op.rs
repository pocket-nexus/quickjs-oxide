//! Execution of `0xFFFF` `PackedStruct` and Tree-Perceus opcodes, kept out of
//! `vm::interp::run_at` so the main dispatch loop stays well below its 16 KiB
//! code-size gate and plain JavaScript benchmarks pay zero overhead.

use alloc::vec::Vec;

use super::{Cx, Frame, Throw, error, property};
use crate::bytecode::{CodeUnit, Insn, Opcode, flags};
use crate::heap::arena::{
    RC_SATURATED, RC_UNIQUE_LEAF, RC_UNIQUE_PARENT, has_unique_children_rc, is_unique_rc,
};
use crate::heap::atom::KeyKind;
use crate::heap::object::ObjectKind;
use crate::runtime::Intrinsic;
use crate::shape::PropertyFlags;
use crate::value::Value;
use crate::vm::frame_flags;

/// Executes `NewPackedStruct`, `ReusePackedStruct`, `GetPackedSlot`,
/// `SetPackedSlot`, and `TakeUniqueSlot`.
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
            let val = get_packed_slot(cx, base, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::SetPackedSlot => set_packed_slot(cx, unit, base, insn),
        Opcode::TakeUniqueSlot => {
            let val = take_unique_slot(cx, base, insn)?;
            cx.heap.vm.registers[base + insn.a as usize] = val;
            Ok(())
        }
        Opcode::GuardPackedStruct => {
            let ok = guard_packed_struct(cx, frame, unit, insn);
            cx.heap.vm.registers[base + insn.a as usize] = Value::bool(ok);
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

/// Checks `GuardPackedStruct`: returns `true` when `reg[b]` is a clean
/// `PackedStruct` matching `unit.packed_schemas[imm]`.
fn guard_packed_struct(cx: &mut Cx<'_>, frame: &Frame, unit: &CodeUnit, insn: Insn) -> bool {
    let val = cx.heap.vm.registers[frame.base as usize + insn.b as usize];
    let Some(sid) = val.as_struct() else {
        return false;
    };
    let desc_idx = insn.imm as u16;
    let proto = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
    let Some(expected) = cx.heap.packed.resolve_unit_schema(
        frame.unit.index(),
        desc_idx,
        proto,
        &unit.packed_schemas[desc_idx as usize],
    ) else {
        return false;
    };
    sid.schema() == expected && cx.heap.packed.slab(expected).is_clean()
}

/// `NewPackedStruct a, b, c, imm`: allocates a `PackedStruct` of
/// `unit.packed_schemas[imm]` initialized from `b .. b + count`. Falls back to
/// an ordinary object if any value violates the schema's field type or if the
/// schema/slot limit is reached.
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
    let tree_mode = insn.c == 2;

    // Copy values out of registers (and clear linearly moved unique inputs if tree_mode).
    let mut vals = [Value::UNDEFINED; 16];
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
    if all_match
        && let Some(schema_id) =
            cx.heap
                .packed
                .resolve_unit_schema(frame.unit.index(), desc_idx, proto, desc)
    {
        let initial_rc = if !tracked {
            RC_SATURATED
        } else if has_unique_child {
            RC_UNIQUE_PARENT
        } else {
            RC_UNIQUE_LEAF
        };
        if let Some(sid) = cx
            .heap
            .alloc_packed_struct(schema_id, initial_rc, &vals[..count])
            .map_err(|error| error::heap_error(cx, error))?
        {
            let slab = cx.heap.packed.slab_mut(schema_id);
            let slot = sid.slot();
            for (i, &v) in vals[..count].iter().enumerate() {
                slab.set_field(slot, i, v);
            }
            #[cfg(feature = "perceus-stats")]
            {
                cx.heap.perceus_stats.packed_allocs += 1;
            }
            return Ok(Value::packed_struct(sid));
        }
    }

    // Fallback: allocate an ordinary object with the exact same keys and values.
    alloc_ordinary_fallback(
        cx,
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
fn reuse_packed_struct(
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
    let tree_mode = insn.c != 0;

    let mut vals = [Value::UNDEFINED; 16];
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

    if let Some(schema_id) = schema_opt {
        let initial_rc = if !keep_unique {
            RC_SATURATED
        } else if has_unique_child {
            RC_UNIQUE_PARENT
        } else {
            RC_UNIQUE_LEAF
        };
        if let Some(sid) = cx
            .heap
            .alloc_packed_struct(schema_id, initial_rc, &vals[..count])
            .map_err(|error| error::heap_error(cx, error))?
        {
            let slab = cx.heap.packed.slab_mut(schema_id);
            let slot = sid.slot();
            for (i, &v) in vals[..count].iter().enumerate() {
                slab.set_field(slot, i, v);
            }
            #[cfg(feature = "perceus-stats")]
            {
                cx.heap.perceus_stats.packed_allocs += 1;
            }
            return Ok(Value::packed_struct(sid));
        }
    }

    alloc_ordinary_fallback(
        cx,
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

/// `GetPackedSlot a, b, c, key`: zero-IC O(1) read on clean `PackedStruct`
/// matching `key` at `slot = c & 0x7f`; falls back to `property::get` on miss.
/// When `c & 0x80 != 0` (primitive-field hint), saturates any non-primitive
/// fallback result so `validate.rs`'s `STATE_SAFE` output stays unconditionally sound.
#[inline]
fn get_packed_slot(cx: &mut Cx<'_>, base: usize, insn: Insn) -> Result<Value, Throw> {
    let obj = cx.heap.vm.registers[base + insn.b as usize];
    let slot = (insn.c & 0x7f) as usize;
    let key = insn.key();
    if let Some(sid) = obj.as_struct() {
        let slab = cx.heap.packed.slab(sid.schema());
        if !slab.is_inflated(sid.slot())
            && slot < slab.field_count()
            && matches!(key.kind(), KeyKind::String(atom) if slab.key(slot) == atom)
        {
            let val = slab.get_field(sid.slot(), slot);
            if (insn.c & 0x80) != 0
                && slab.field_type(slot) == crate::heap::packed::PackedFieldType::Any
            {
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

/// `SetPackedSlot a, b, c, key`: zero-IC O(1) write on clean `PackedStruct`
/// matching `key` at `slot = c & 0x7f` when `value` matches the field's type;
/// falls back to `property::set` (inflating if needed) on miss.
#[inline]
fn set_packed_slot(cx: &mut Cx<'_>, unit: &CodeUnit, base: usize, insn: Insn) -> Result<(), Throw> {
    let obj = cx.heap.vm.registers[base + insn.a as usize];
    let value = cx.heap.vm.registers[base + insn.b as usize];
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
