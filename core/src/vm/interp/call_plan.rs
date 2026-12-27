//! Complete a planned call without publishing a frame. Admission preserves
//! polling, stack capacity and receiver normalization. `EMPTY` means miss:
//! ordinary entry runs the unchanged body. Reads may not allocate or call JS;
//! a store commits only after every guard has passed, with no later miss, so
//! fallback never replays an observable write. Hit statistics and dead-root
//! cleanup are committed only on success.

use super::*;
use crate::bytecode::call_plan::CallPlan;

/// Own-slot fast path against an already-loaded `ObjectHeader`; prototype and
/// array `.length` hits fall into a cold out-of-line helper so hot arms stay
/// straight-line and compact. Passing `&IcEntry` avoids 16-byte stack copies
/// and store-to-load forwarding stalls on the scalar field checks.
#[inline(always)]
fn get_hit_own(heap: &Heap, entry: &IcEntry, header: &ObjectHeader) -> Option<Value> {
    if header.shape.0 == entry.w0 && entry.w1 == NONE {
        return Some(heap.values.get_at(header.slots_start + entry.w2));
    }
    get_hit_header_slow(heap, entry, header)
}

/// Prototype-slot fast path for method lookups against an already-loaded
/// `ObjectHeader`; own-slot methods and array `.length` fall into the shared
/// cold helper.
#[inline(always)]
fn get_hit_proto(heap: &Heap, entry: &IcEntry, header: &ObjectHeader) -> Option<Value> {
    if header.shape.0 == entry.w0 && entry.w1 != NONE && heap.cells.get(entry.w3).valid {
        return Some(
            heap.values
                .get_at(heap.objects.get(entry.w1).slots_start + entry.w2),
        );
    }
    get_hit_header_slow(heap, entry, header)
}

#[cold]
#[inline(never)]
fn get_hit_header_slow(heap: &Heap, entry: &IcEntry, header: &ObjectHeader) -> Option<Value> {
    if header.shape.0 != entry.w0 {
        if entry.w0 == ic::LENGTH_TAG && header.kind == ObjectKind::Array {
            return Some(property::length_value(header.payload));
        }
        return None;
    }
    if entry.w1 == NONE {
        return Some(heap.values.get_at(header.slots_start + entry.w2));
    }
    if !heap.cells.get(entry.w3).valid {
        return None;
    }
    Some(
        heap.values
            .get_at(heap.objects.get(entry.w1).slots_start + entry.w2),
    )
}

#[inline(always)]
fn get_hit_val_own(heap: &Heap, entry: &IcEntry, receiver: Value) -> Option<Value> {
    if let Some(id) = receiver.as_object() {
        get_hit_own(heap, entry, heap.objects.get(id.0))
    } else {
        get_hit_non_object_slow(heap, entry, receiver)
    }
}

#[cold]
#[inline(never)]
fn get_hit_non_object_slow(heap: &Heap, entry: &IcEntry, receiver: Value) -> Option<Value> {
    ic::get_hit(
        &heap.objects,
        &heap.cells,
        &heap.values,
        &heap.strings,
        *entry,
        receiver,
    )
}

/// Out-of-line general property IC probe used by less-specialized arms so
/// `call_plan::value` neither materializes a closure environment in its
/// prologue nor duplicates `ic::get_hit` across arms.
#[inline(never)]
fn get_hit_site(heap: &Heap, ic_base: usize, site: u8, receiver: Value) -> Option<Value> {
    ic::get_hit(
        &heap.objects,
        &heap.cells,
        &heap.values,
        &heap.strings,
        heap.ics.entries[ic_base + site as usize],
        receiver,
    )
}

#[cold]
#[inline(never)]
fn set_hit_cold(heap: &mut Heap, ic_idx: usize, receiver: Value, value: Value) -> bool {
    let entry = heap.ics.entries[ic_idx];
    ic::set_hit(
        &mut heap.objects,
        &heap.cells,
        &mut heap.values,
        entry,
        receiver,
        value,
    )
}

#[inline(always)]
fn global_hit(heap: &Heap, ic_base: usize, site: u16) -> Option<Value> {
    let entry = &heap.ics.entries[ic_base + site as usize];
    if entry.w0 != heap.global_generation {
        return None;
    }
    let start = heap.objects.get(entry.w3).slots_start;
    Some(heap.values.get_at(start + entry.w1))
}

#[cold]
#[inline(never)]
fn load_const_cold(heap: &Heap, bytecode: BytecodeId, imm: u32) -> Value {
    let constants = heap.payloads.bytecode.get(bytecode.index());
    debug_assert!(imm < constants.constant_count);
    heap.values.get(constants.constants, imm)
}

#[inline(always)]
fn constant_value(heap: &Heap, bytecode: BytecodeId, op: Opcode, imm: u32) -> Value {
    match op {
        Opcode::LoadInt => Value::int32(imm as i32),
        Opcode::LoadUndefined => Value::UNDEFINED,
        Opcode::LoadNull => Value::NULL,
        Opcode::LoadTrue => Value::TRUE,
        Opcode::LoadFalse => Value::FALSE,
        Opcode::LoadConst => load_const_cold(heap, bytecode, imm),
        _ => unreachable!("a planned constant"),
    }
}

#[inline(always)]
fn plan_reg(heap: &Heap, base: usize, argc: usize, this: Value, r: u8) -> Value {
    if r == 0 {
        this
    } else if r as usize <= argc {
        heap.vm.registers[base + r as usize]
    } else {
        Value::UNDEFINED
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn commit_plan(
    heap: &mut Heap,
    unit: &CodeUnit,
    base: usize,
    argc: usize,
    this: Value,
    clear_end: usize,
    polls: u32,
    hits: u8,
    global_hits: u8,
    store_hit: bool,
) {
    heap.vm.poll -= polls;
    let first = base + 1 + argc.min(unit.parameter_count as usize);
    let rooted_end = clear_end.min(heap.vm.top as usize);
    if first < rooted_end {
        heap.vm.registers[first..rooted_end].fill(Value::UNDEFINED);
    }
    heap.vm.registers[base] = this;
    for _ in 0..hits {
        heap.ics.count_hit(IcKind::Get);
    }
    for _ in 0..global_hits {
        heap.ics.count_hit(IcKind::Global);
    }
    if store_hit {
        heap.ics.count_hit(IcKind::Set);
    }
}

#[inline(never)]
pub(super) fn value(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    plan: &CallPlan,
    base: usize,
    argc: usize,
    this: Value,
    bytecode: BytecodeId,
) -> Value {
    let end = base + unit.register_count as usize;
    if cx.heap.vm.poll <= 1
        || end + SPAN > cx.heap.vm.registers.len()
        || (unit.has(flags::ARGUMENTS) && argc > unit.parameter_count as usize)
    {
        return Value::EMPTY;
    }
    let this = if unit.has(flags::STRICT) || this.as_object().is_some() {
        this
    } else if this.is_undefined() || this.is_null() {
        Value::object(cx.realm.global())
    } else {
        return Value::EMPTY;
    };
    let Some(ic_base) = unit.ic_base() else {
        // First entry must publish the range before a plan can probe it.
        return Value::EMPTY;
    };
    let static_code = cx.static_code;
    let heap = &mut *cx.heap;
    let ic_base = ic_base as usize;
    let mut global_hits = 0u8;
    let mut store_hit = false;
    let (value, hits) = match *plan {
        CallPlan::None => return Value::EMPTY,
        CallPlan::Transfer { .. } => {
            return eval_transfer(static_code, heap, unit, plan, base, argc, this);
        }
        CallPlan::Delegate { .. } => {
            return eval_delegate(static_code, heap, unit, plan, base, argc, this);
        }
        CallPlan::Register(r) => (plan_reg(heap, base, argc, this, r), 0),
        CallPlan::Constant { op, imm } => (constant_value(heap, bytecode, op, imm), 0),
        CallPlan::BitTestOrCompare {
            base: recv_base,
            left,
            left_global,
            right,
            right_global,
            op,
        } => {
            let receiver = plan_reg(heap, base, argc, this, recv_base);
            let left_entry = &heap.ics.entries[ic_base + left as usize];
            if let Some(receiver_id) = receiver.as_object() {
                let receiver_header = heap.objects.get(receiver_id.0);
                let Some(left_i32) =
                    get_hit_own(heap, left_entry, receiver_header).and_then(Value::as_int32)
                else {
                    return Value::EMPTY;
                };
                let Some(mask) =
                    global_hit(heap, ic_base, u16::from(left_global)).and_then(Value::as_int32)
                else {
                    return Value::EMPTY;
                };
                global_hits = 1;
                if left_i32 & mask != 0 {
                    (Value::TRUE, 1)
                } else {
                    let right_entry = &heap.ics.entries[ic_base + right as usize];
                    let right_val = if right_entry.w0 == left_entry.w0
                        && left_entry.w1 == NONE
                        && right_entry.w1 == NONE
                        && right_entry.w2 == left_entry.w2
                    {
                        Value::int32(left_i32)
                    } else {
                        let Some(val) = get_hit_own(heap, right_entry, receiver_header) else {
                            return Value::EMPTY;
                        };
                        val
                    };
                    let Some(other) = global_hit(heap, ic_base, u16::from(right_global)) else {
                        return Value::EMPTY;
                    };
                    let Some(ord) = order(right_val, other) else {
                        return Value::EMPTY;
                    };
                    global_hits = 2;
                    (Value::bool(JUMP_MASKS[op as usize] & ord != 0), 2)
                }
            } else {
                let Some((val, hits, g_hits)) = bit_test_or_compare_primitive(
                    heap,
                    ic_base,
                    receiver,
                    left,
                    left_global,
                    right,
                    right_global,
                    op,
                ) else {
                    return Value::EMPTY;
                };
                global_hits = g_hits;
                (val, hits)
            }
        }
        CallPlan::Update {
            base: recv_base,
            read,
            global: site,
            op,
            write,
        } => {
            let receiver = plan_reg(heap, base, argc, this, recv_base);
            let Some(receiver_id) = receiver.as_object() else {
                return Value::EMPTY;
            };
            let header = heap.objects.get(receiver_id.0);
            let shape = header.shape.0;
            let slots_start = header.slots_start;
            let read_entry = &heap.ics.entries[ic_base + read as usize];
            let Some(left) = (if shape == read_entry.w0 && read_entry.w1 == NONE {
                Some(heap.values.get_at(slots_start + read_entry.w2))
            } else {
                get_hit_header_slow(heap, read_entry, header)
            })
            .and_then(Value::as_int32) else {
                return Value::EMPTY;
            };
            let Some(right) = global_hit(heap, ic_base, site).and_then(Value::as_int32) else {
                return Value::EMPTY;
            };
            let value = match op {
                Opcode::BitAnd => Value::int32(left & right),
                Opcode::BitOr => Value::int32(left | right),
                Opcode::BitXor => Value::int32(left ^ right),
                Opcode::Shl => Value::int32(left.wrapping_shl(right as u32 & 31)),
                Opcode::Sar => Value::int32(left >> (right as u32 & 31)),
                Opcode::Shr => number::number(((left as u32) >> (right as u32 & 31)) as f64),
                _ => unreachable!("a planned integer update"),
            };
            let write_idx = ic_base + write as usize;
            let write_entry = &heap.ics.entries[write_idx];
            if write_entry.w0 == shape && write_entry.w1 == shape {
                heap.values.set_at(slots_start + write_entry.w2, value);
            } else if !set_hit_cold(heap, write_idx, receiver, value) {
                return Value::EMPTY;
            }
            global_hits = 1;
            store_hit = true;
            (Value::UNDEFINED, 1)
        }
        CallPlan::Field {
            base: recv_base,
            site,
        } => {
            let Some(value) = get_hit_val_own(
                heap,
                &heap.ics.entries[ic_base + site as usize],
                plan_reg(heap, base, argc, this, recv_base),
            ) else {
                return Value::EMPTY;
            };
            (value, 1)
        }
        CallPlan::Chain {
            base: recv_base,
            first,
            second,
        } => {
            let Some(first) = get_hit_site(
                heap,
                ic_base,
                first,
                plan_reg(heap, base, argc, this, recv_base),
            ) else {
                return Value::EMPTY;
            };
            let Some(value) = get_hit_site(heap, ic_base, second, first) else {
                return Value::EMPTY;
            };
            (value, 2)
        }
        CallPlan::Compare {
            left,
            right,
            left_site,
            right_site,
            op,
        } => {
            let Some(left) = get_hit_site(
                heap,
                ic_base,
                left_site,
                plan_reg(heap, base, argc, this, left),
            ) else {
                return Value::EMPTY;
            };
            let Some(right) = get_hit_site(
                heap,
                ic_base,
                right_site,
                plan_reg(heap, base, argc, this, right),
            ) else {
                return Value::EMPTY;
            };
            let Some(ord) = order(left, right) else {
                return Value::EMPTY;
            };
            (Value::bool(JUMP_MASKS[op as usize] & ord != 0), 2)
        }
        CallPlan::Element {
            base: recv_base,
            site,
            index,
        } => {
            let Some(receiver) = get_hit_site(
                heap,
                ic_base,
                site,
                plan_reg(heap, base, argc, this, recv_base),
            ) else {
                return Value::EMPTY;
            };
            let (Some(object), Some(index)) = (
                receiver.as_object(),
                plan_reg(heap, base, argc, this, index).as_int32(),
            ) else {
                return Value::EMPTY;
            };
            if index < 0 {
                return Value::EMPTY;
            }
            let header = heap.objects.get(object.index());
            let elements = header.elements();
            if index as u32 >= elements.len
                || (header.kind == ObjectKind::Array && index as u32 >= header.payload)
            {
                return Value::EMPTY;
            }
            (heap.values.get(elements, index as u32), 1)
        }
        CallPlan::GlobalCompare {
            left,
            left_site,
            global,
            right_site,
            op,
        } => {
            let Some(left) = get_hit_site(
                heap,
                ic_base,
                left_site,
                plan_reg(heap, base, argc, this, left),
            ) else {
                return Value::EMPTY;
            };
            let Some(global_val) = global_hit(heap, ic_base, global) else {
                return Value::EMPTY;
            };
            let Some(right) = get_hit_site(heap, ic_base, right_site, global_val) else {
                return Value::EMPTY;
            };
            let Some(ord) = order(left, right) else {
                return Value::EMPTY;
            };
            global_hits = 1;
            (Value::bool(JUMP_MASKS[op as usize] & ord != 0), 2)
        }
        CallPlan::Select {
            base: recv_base,
            left_site,
            global,
            right_site,
            op,
            taken,
            fallthrough,
        } => {
            let receiver = plan_reg(heap, base, argc, this, recv_base);
            if let Some(receiver_id) = receiver.as_object() {
                let receiver_header = heap.objects.get(receiver_id.0);
                let Some(left) = get_hit_own(
                    heap,
                    &heap.ics.entries[ic_base + left_site as usize],
                    receiver_header,
                ) else {
                    return Value::EMPTY;
                };
                let Some(global_val) = global_hit(heap, ic_base, u16::from(global)) else {
                    return Value::EMPTY;
                };
                let Some(right) = get_hit_val_own(
                    heap,
                    &heap.ics.entries[ic_base + right_site as usize],
                    global_val,
                ) else {
                    return Value::EMPTY;
                };
                let Some(ord) = order(left, right) else {
                    return Value::EMPTY;
                };
                let site = if JUMP_MASKS[op as usize] & ord != 0 {
                    taken
                } else {
                    fallthrough
                };
                let Some(value) = get_hit_own(
                    heap,
                    &heap.ics.entries[ic_base + site as usize],
                    receiver_header,
                ) else {
                    return Value::EMPTY;
                };
                global_hits = 1;
                (value, 3)
            } else {
                let Some(value) = select_primitive(
                    heap,
                    ic_base,
                    receiver,
                    left_site,
                    global,
                    right_site,
                    op,
                    taken,
                    fallthrough,
                ) else {
                    return Value::EMPTY;
                };
                global_hits = 1;
                (value, 3)
            }
        }
        CallPlan::Store {
            base: recv_base,
            value,
            site,
        } => {
            let object = plan_reg(heap, base, argc, this, recv_base);
            let value = plan_reg(heap, base, argc, this, value);
            let write_idx = ic_base + site as usize;
            let entry = &heap.ics.entries[write_idx];
            if let Some(id) = object.as_object() {
                let header = heap.objects.get(id.0);
                if entry.w0 == header.shape.0 && entry.w1 == entry.w0 {
                    heap.values.set_at(header.slots_start + entry.w2, value);
                } else if !set_hit_cold(heap, write_idx, object, value) {
                    return Value::EMPTY;
                }
            } else {
                return Value::EMPTY;
            }
            store_hit = true;
            (Value::UNDEFINED, 0)
        }
        CallPlan::StoreConstant {
            base: recv_base,
            site,
            op,
            imm,
        } => {
            let object = plan_reg(heap, base, argc, this, recv_base);
            let value = constant_value(heap, bytecode, op, imm);
            if !set_hit_cold(heap, ic_base + site as usize, object, value) {
                return Value::EMPTY;
            }
            store_hit = true;
            (Value::UNDEFINED, 0)
        }
        CallPlan::GlobalStore {
            base: recv_base,
            global,
            read_site,
            write_site,
        } => {
            let object = plan_reg(heap, base, argc, this, recv_base);
            let Some(global_val) = global_hit(heap, ic_base, global) else {
                return Value::EMPTY;
            };
            let Some(value) = get_hit_site(heap, ic_base, read_site, global_val) else {
                return Value::EMPTY;
            };
            if !set_hit_cold(heap, ic_base + write_site as usize, object, value) {
                return Value::EMPTY;
            }
            global_hits = 1;
            store_hit = true;
            (Value::UNDEFINED, 1)
        }
    };
    if value.is_empty() {
        return Value::EMPTY;
    }
    commit_plan(
        heap,
        unit,
        base,
        argc,
        this,
        end,
        1,
        hits,
        global_hits,
        store_hit,
    );
    value
}

#[inline(never)]
fn eval_delegate(
    static_code: &CodeStore,
    heap: &mut Heap,
    unit: &CodeUnit,
    plan: &CallPlan,
    base: usize,
    argc: usize,
    this: Value,
) -> Value {
    let CallPlan::Delegate {
        base: receiver_base,
        receiver: receiver_site,
        method,
        call,
        argument,
        argc: inner_argc,
    } = *plan
    else {
        return Value::EMPTY;
    };
    if heap.vm.poll <= 2 {
        return Value::EMPTY;
    }
    let ic_base = unit.active_ic_base();
    let Some(receiver) = get_hit_val_own(
        heap,
        &heap.ics.entries[ic_base + receiver_site as usize],
        plan_reg(heap, base, argc, this, receiver_base),
    ) else {
        return Value::EMPTY;
    };
    let Some(receiver_id) = receiver.as_object() else {
        return Value::EMPTY;
    };
    let receiver_header = heap.objects.get(receiver_id.0);
    let Some(function) = get_hit_proto(
        heap,
        &heap.ics.entries[ic_base + method as usize],
        receiver_header,
    ) else {
        return Value::EMPTY;
    };
    let Some((next, next_plan)) = read_target(static_code, heap, function) else {
        return Value::EMPTY;
    };
    if !matches!(
        *next_plan,
        CallPlan::Field { .. }
            | CallPlan::Chain { .. }
            | CallPlan::Element { .. }
            | CallPlan::Select { .. }
            | CallPlan::Register(_)
    ) {
        return Value::EMPTY;
    }
    let end = base + unit.register_count as usize;
    let next_end = base + call as usize + 1 + next.register_count as usize;
    let clear_end = end.max(next_end);
    if clear_end + SPAN > heap.vm.registers.len() {
        return Value::EMPTY;
    }
    if next.has(flags::ARGUMENTS) && u16::from(inner_argc) > next.parameter_count {
        return Value::EMPTY;
    }
    let Some(next_ic_base) = next.ic_base() else {
        return Value::EMPTY;
    };
    let next_ic = next_ic_base as usize;
    let value = match *next_plan {
        CallPlan::Field { base: 0, site } => {
            let Some(val) = get_hit_own(
                heap,
                &heap.ics.entries[next_ic + site as usize],
                receiver_header,
            ) else {
                return Value::EMPTY;
            };
            val
        }
        CallPlan::Chain {
            base: 0,
            first,
            second,
        } => {
            let Some(first_val) = get_hit_own(
                heap,
                &heap.ics.entries[next_ic + first as usize],
                receiver_header,
            ) else {
                return Value::EMPTY;
            };
            let Some(val) = ic::get_hit(
                &heap.objects,
                &heap.cells,
                &heap.values,
                &heap.strings,
                heap.ics.entries[next_ic + second as usize],
                first_val,
            ) else {
                return Value::EMPTY;
            };
            val
        }
        CallPlan::Element {
            base: 0,
            site,
            index,
        } => {
            let Some(arr_val) = get_hit_own(
                heap,
                &heap.ics.entries[next_ic + site as usize],
                receiver_header,
            ) else {
                return Value::EMPTY;
            };
            let Some(arr_id) = arr_val.as_object() else {
                return Value::EMPTY;
            };
            let idx_val = match index {
                0 => receiver,
                1 if inner_argc == 1 => plan_reg(heap, base, argc, this, argument),
                _ => Value::UNDEFINED,
            };
            let Some(idx) = idx_val.as_int32() else {
                return Value::EMPTY;
            };
            if idx < 0 {
                return Value::EMPTY;
            }
            let arr_header = heap.objects.get(arr_id.index());
            let elements = arr_header.elements();
            if idx as u32 >= elements.len
                || (arr_header.kind == ObjectKind::Array && idx as u32 >= arr_header.payload)
            {
                return Value::EMPTY;
            }
            heap.values.get(elements, idx as u32)
        }
        _ => delegated_read_slow(
            heap,
            next_ic,
            next_plan,
            receiver,
            receiver_header,
            plan_reg(heap, base, argc, this, argument),
            inner_argc,
        ),
    };
    if value.is_empty() {
        return Value::EMPTY;
    }
    let (hits, globals) = read_hits(next_plan);
    commit_plan(
        heap,
        unit,
        base,
        argc,
        this,
        clear_end,
        2,
        hits + 2,
        globals,
        false,
    );
    value
}

#[inline(never)]
fn eval_transfer(
    static_code: &CodeStore,
    heap: &mut Heap,
    unit: &CodeUnit,
    plan: &CallPlan,
    base: usize,
    argc: usize,
    this: Value,
) -> Value {
    let CallPlan::Transfer {
        base: receiver_base,
        target,
        source,
        target_call,
        source_call,
        read,
        write,
    } = *plan
    else {
        return Value::EMPTY;
    };
    if heap.vm.poll <= 3 {
        return Value::EMPTY;
    }
    let ic_base = unit.active_ic_base();
    let receiver = plan_reg(heap, base, argc, this, receiver_base);
    let Some(receiver_id) = receiver.as_object() else {
        return Value::EMPTY;
    };
    let receiver_header = heap.objects.get(receiver_id.0);
    let Some(target_fn) = get_hit_proto(
        heap,
        &heap.ics.entries[ic_base + target as usize],
        receiver_header,
    ) else {
        return Value::EMPTY;
    };
    let Some((target_unit, target_plan)) = read_target(static_code, heap, target_fn) else {
        return Value::EMPTY;
    };
    let Some(source_fn) = get_hit_proto(
        heap,
        &heap.ics.entries[ic_base + source as usize],
        receiver_header,
    ) else {
        return Value::EMPTY;
    };
    let Some((source_unit, source_plan)) = read_target(static_code, heap, source_fn) else {
        return Value::EMPTY;
    };
    let end = base + unit.register_count as usize;
    let target_end = base + target_call as usize + 1 + target_unit.register_count as usize;
    let source_end = base + source_call as usize + 1 + source_unit.register_count as usize;
    let clear_end = end.max(target_end).max(source_end);
    if clear_end + SPAN > heap.vm.registers.len() {
        return Value::EMPTY;
    }
    let Some(target_ic_base) = target_unit.ic_base() else {
        return Value::EMPTY;
    };
    let Some(source_ic_base) = source_unit.ic_base() else {
        return Value::EMPTY;
    };
    let t_ic = target_ic_base as usize;
    let s_ic = source_ic_base as usize;
    let (target_val, source_val) = if let (
        CallPlan::Select {
            base: 0,
            left_site: t_left,
            global: t_global,
            right_site: t_right,
            op: t_op,
            taken: t_taken,
            fallthrough: t_fallthrough,
        },
        CallPlan::Select {
            base: 0,
            left_site: s_left,
            global: s_global,
            right_site: s_right,
            op: s_op,
            taken: s_taken,
            fallthrough: s_fallthrough,
        },
    ) = (*target_plan, *source_plan)
        && t_op == s_op
        && let Some(pair) = paired_select_fast(
            heap,
            receiver_header,
            t_ic,
            s_ic,
            t_left,
            s_left,
            t_global,
            s_global,
            t_right,
            s_right,
            t_op,
            t_taken,
            t_fallthrough,
            s_taken,
            s_fallthrough,
        ) {
        pair
    } else {
        let Some(pair) = transfer_read_fallback(
            heap,
            t_ic,
            target_plan,
            s_ic,
            source_plan,
            receiver,
            receiver_header,
        ) else {
            return Value::EMPTY;
        };
        pair
    };
    let Some(target_id) = target_val.as_object() else {
        return Value::EMPTY;
    };
    let Some(value) = get_hit_val_own(heap, &heap.ics.entries[ic_base + read as usize], source_val)
    else {
        return Value::EMPTY;
    };
    if value.is_empty() {
        return Value::EMPTY;
    }
    let write_idx = ic_base + write as usize;
    let write_entry = &heap.ics.entries[write_idx];
    let target_header = heap.objects.get(target_id.0);
    if write_entry.w0 == target_header.shape.0 && write_entry.w1 == write_entry.w0 {
        heap.values
            .set_at(target_header.slots_start + write_entry.w2, value);
    } else if !set_hit_cold(heap, write_idx, target_val, value) {
        return Value::EMPTY;
    }
    let (target_hits, target_globals) = read_hits(target_plan);
    let (source_hits, source_globals) = read_hits(source_plan);
    commit_plan(
        heap,
        unit,
        base,
        argc,
        this,
        clear_end,
        3,
        3 + target_hits + source_hits,
        target_globals + source_globals,
        true,
    );
    Value::UNDEFINED
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn paired_select_fast(
    heap: &Heap,
    receiver_header: &ObjectHeader,
    t_ic: usize,
    s_ic: usize,
    t_left: u8,
    s_left: u8,
    t_global: u8,
    s_global: u8,
    t_right: u8,
    s_right: u8,
    op: Opcode,
    t_taken: u8,
    t_fallthrough: u8,
    s_taken: u8,
    s_fallthrough: u8,
) -> Option<(Value, Value)> {
    let t_left_entry = &heap.ics.entries[t_ic + t_left as usize];
    let s_left_entry = &heap.ics.entries[s_ic + s_left as usize];
    let t_g_entry = &heap.ics.entries[t_ic + t_global as usize];
    let s_g_entry = &heap.ics.entries[s_ic + s_global as usize];
    let t_r_entry = &heap.ics.entries[t_ic + t_right as usize];
    let s_r_entry = &heap.ics.entries[s_ic + s_right as usize];
    let global_gen = heap.global_generation;
    if t_left_entry.w0 != receiver_header.shape.0
        || t_left_entry.w1 != NONE
        || s_left_entry.w0 != receiver_header.shape.0
        || s_left_entry.w1 != NONE
        || t_left_entry.w2 != s_left_entry.w2
        || t_g_entry.w0 != global_gen
        || s_g_entry.w0 != global_gen
        || t_g_entry.w1 != s_g_entry.w1
        || t_g_entry.w3 != s_g_entry.w3
    {
        return None;
    }
    let g_start = heap.objects.get(t_g_entry.w3).slots_start;
    let g_obj = heap.values.get_at(g_start + t_g_entry.w1).as_object()?;
    let g_header = heap.objects.get(g_obj.0);
    if t_r_entry.w0 != g_header.shape.0
        || t_r_entry.w1 != NONE
        || s_r_entry.w0 != g_header.shape.0
        || s_r_entry.w1 != NONE
        || t_r_entry.w2 != s_r_entry.w2
    {
        return None;
    }
    let left = heap
        .values
        .get_at(receiver_header.slots_start + t_left_entry.w2);
    let right = heap.values.get_at(g_header.slots_start + t_r_entry.w2);
    let ord = order(left, right)?;
    let taken = JUMP_MASKS[op as usize] & ord != 0;
    let t_site = if taken { t_taken } else { t_fallthrough };
    let s_site = if taken { s_taken } else { s_fallthrough };
    let tv = get_hit_own(
        heap,
        &heap.ics.entries[t_ic + t_site as usize],
        receiver_header,
    )?;
    let sv = get_hit_own(
        heap,
        &heap.ics.entries[s_ic + s_site as usize],
        receiver_header,
    )?;
    Some((tv, sv))
}

#[cold]
#[inline(never)]
fn transfer_read_fallback(
    heap: &Heap,
    target_ic_base: usize,
    target_plan: &CallPlan,
    source_ic_base: usize,
    source_plan: &CallPlan,
    receiver: Value,
    receiver_header: &ObjectHeader,
) -> Option<(Value, Value)> {
    let tv = delegated_read_slow(
        heap,
        target_ic_base,
        target_plan,
        receiver,
        receiver_header,
        Value::UNDEFINED,
        0,
    );
    if tv.is_empty() {
        return None;
    }
    let sv = delegated_read_slow(
        heap,
        source_ic_base,
        source_plan,
        receiver,
        receiver_header,
        Value::UNDEFINED,
        0,
    );
    if sv.is_empty() {
        return None;
    }
    Some((tv, sv))
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn bit_test_or_compare_primitive(
    heap: &Heap,
    ic_base: usize,
    receiver: Value,
    left: u8,
    left_global: u8,
    right: u8,
    right_global: u8,
    op: Opcode,
) -> Option<(Value, u8, u8)> {
    let left_val = get_hit_site(heap, ic_base, left, receiver).and_then(Value::as_int32)?;
    let mask = global_hit(heap, ic_base, u16::from(left_global)).and_then(Value::as_int32)?;
    if left_val & mask != 0 {
        return Some((Value::TRUE, 1, 1));
    }
    let right_val = get_hit_site(heap, ic_base, right, receiver)?;
    let other = global_hit(heap, ic_base, u16::from(right_global))?;
    let ord = order(right_val, other)?;
    Some((Value::bool(JUMP_MASKS[op as usize] & ord != 0), 2, 2))
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn select_primitive(
    heap: &Heap,
    ic_base: usize,
    receiver: Value,
    left_site: u8,
    global_site: u8,
    right_site: u8,
    op: Opcode,
    taken: u8,
    fallthrough: u8,
) -> Option<Value> {
    let left = get_hit_site(heap, ic_base, left_site, receiver)?;
    let global_val = global_hit(heap, ic_base, u16::from(global_site))?;
    let right = get_hit_site(heap, ic_base, right_site, global_val)?;
    let ord = order(left, right)?;
    let site = if JUMP_MASKS[op as usize] & ord != 0 {
        taken
    } else {
        fallthrough
    };
    get_hit_site(heap, ic_base, site, receiver)
}

#[cold]
#[inline(never)]
fn delegated_read_slow(
    heap: &Heap,
    ic_base: usize,
    plan: &CallPlan,
    this: Value,
    this_header: &ObjectHeader,
    argument: Value,
    argc: u8,
) -> Value {
    macro_rules! need {
        ($value:expr) => {
            match $value {
                Some(value) => value,
                None => return Value::EMPTY,
            }
        };
    }
    let reg = |r| match r {
        0 => this,
        1 if argc == 1 => argument,
        _ => Value::UNDEFINED,
    };
    let get_base = |base: u8, site: u8| {
        if base == 0 {
            get_hit_header_slow(
                heap,
                &heap.ics.entries[ic_base + site as usize],
                this_header,
            )
        } else {
            get_hit_site(heap, ic_base, site, reg(base))
        }
    };
    match *plan {
        CallPlan::Register(r) => reg(r),
        CallPlan::Field { base, site } => need!(get_base(base, site)),
        CallPlan::Chain {
            base,
            first,
            second,
        } => {
            let first = need!(get_base(base, first));
            need!(get_hit_site(heap, ic_base, second, first))
        }
        CallPlan::Element { base, site, index } => {
            let receiver = need!(need!(get_base(base, site)).as_object());
            let index = need!(reg(index).as_int32());
            if index < 0 {
                return Value::EMPTY;
            }
            let header = heap.objects.get(receiver.index());
            let elements = header.elements();
            if index as u32 >= elements.len
                || (header.kind == ObjectKind::Array && index as u32 >= header.payload)
            {
                return Value::EMPTY;
            }
            heap.values.get(elements, index as u32)
        }
        CallPlan::Select {
            base,
            left_site,
            global,
            right_site,
            op,
            taken,
            fallthrough,
        } => {
            let left = need!(get_base(base, left_site));
            let global_val = need!(global_hit(heap, ic_base, u16::from(global)));
            let right = need!(get_hit_site(heap, ic_base, right_site, global_val));
            let ord = need!(order(left, right));
            let site = if JUMP_MASKS[op as usize] & ord != 0 {
                taken
            } else {
                fallthrough
            };
            need!(get_base(base, site))
        }
        _ => Value::EMPTY,
    }
}

#[inline]
fn read_target<'a>(
    code: &'a CodeStore,
    heap: &Heap,
    function: Value,
) -> Option<(&'a CodeUnit, &'a CallPlan)> {
    let function = function.as_object()?;
    if heap.object_kind(function) != ObjectKind::Function {
        return None;
    }
    let record = heap.function_record(function);
    if record.bytecode == NONE {
        return None;
    }
    let id = heap.bytecode_unit(BytecodeId(record.bytecode));
    if id.is_dynamic() {
        return None;
    }
    Some(code.call_entry(id))
}

#[inline]
fn read_hits(plan: &CallPlan) -> (u8, u8) {
    match plan {
        CallPlan::Field { .. } | CallPlan::Element { .. } => (1, 0),
        CallPlan::Chain { .. } => (2, 0),
        CallPlan::Select { .. } => (3, 1),
        _ => (0, 0),
    }
}
