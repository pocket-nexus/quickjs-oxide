//! Complete a planned call without publishing a frame. Admission preserves
//! polling, stack capacity and receiver normalization. `EMPTY` means miss:
//! ordinary entry runs the unchanged body. Reads may not allocate or call JS;
//! a store commits only after every guard has passed, with no later miss, so
//! fallback never replays an observable write. Hit statistics and dead-root
//! cleanup are committed only on success.

use super::*;
use crate::bytecode::call_plan::CallPlan;
use crate::shape::ValidityCell;

/// Property read against an already-loaded `ObjectHeader`, preserving own-slot
/// hits, array `.length` hits, and validity-cell-checked prototype hits without
/// repeating `Value::as_object` or `objects.get`.
#[inline(always)]
fn get_hit_header(
    objects: &Arena<ObjectHeader>,
    cells: &Arena<ValidityCell>,
    values: &ValueHeap,
    entry: IcEntry,
    header: &ObjectHeader,
) -> Option<Value> {
    if header.shape.0 != entry.w0 {
        if entry.w0 == ic::LENGTH_TAG && header.kind == ObjectKind::Array {
            return Some(property::length_value(header.payload));
        }
        return None;
    }
    if entry.w1 == NONE {
        return Some(values.get_at(header.slots_start + entry.w2));
    }
    if !cells.get(entry.w3).valid {
        return None;
    }
    Some(values.get_at(objects.get(entry.w1).slots_start + entry.w2))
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
    let heap = &mut *cx.heap;
    let Some(ic_base) = unit.ic_base() else {
        // First entry must publish the range before a plan can probe it.
        return Value::EMPTY;
    };
    let ic_base = ic_base as usize;
    let reg = |r: u8| {
        if r == 0 {
            this
        } else if r as usize <= argc {
            heap.vm.registers[base + r as usize]
        } else {
            Value::UNDEFINED
        }
    };
    let get = |receiver, site: u8| {
        ic::get_hit(
            &heap.objects,
            &heap.cells,
            &heap.values,
            &heap.strings,
            heap.ics.entries[ic_base + site as usize],
            receiver,
        )
    };
    let constant = |op, imm| match op {
        Opcode::LoadInt => Value::int32(imm as i32),
        Opcode::LoadConst => {
            let constants = heap.payloads.bytecode.get(bytecode.index());
            debug_assert!(imm < constants.constant_count);
            heap.values.get(constants.constants, imm)
        }
        Opcode::LoadUndefined => Value::UNDEFINED,
        Opcode::LoadNull => Value::NULL,
        Opcode::LoadTrue => Value::TRUE,
        Opcode::LoadFalse => Value::FALSE,
        _ => unreachable!("a planned constant"),
    };
    let global = |site: u16| {
        let entry = heap.ics.entries[ic_base + site as usize];
        if entry.w0 != heap.global_generation {
            return None;
        }
        let start = heap.objects.get(entry.w3).slots_start;
        Some(heap.values.get_at(start + entry.w1))
    };
    let mut global_hits = 0u8;
    let mut store_hit = false;
    let mut polls = 1u32;
    let mut clear_end = end;
    let (value, hits) = match *plan {
        CallPlan::None => return Value::EMPTY,
        CallPlan::Register(r) => (reg(r), 0),
        CallPlan::Constant { op, imm } => (constant(op, imm), 0),
        CallPlan::Transfer {
            base: receiver_base,
            target,
            source,
            target_call,
            source_call,
            read,
            write,
        } => {
            if heap.vm.poll <= 3 {
                return Value::EMPTY;
            }
            let receiver = reg(receiver_base);
            let Some(receiver_id) = receiver.as_object() else {
                return Value::EMPTY;
            };
            let receiver_header = *heap.objects.get(receiver_id.0);
            let Some(target_fn) = get_hit_header(
                &heap.objects,
                &heap.cells,
                &heap.values,
                heap.ics.entries[ic_base + target as usize],
                &receiver_header,
            ) else {
                return Value::EMPTY;
            };
            let Some((target_unit, target_plan)) = read_target(cx.static_code, heap, target_fn)
            else {
                return Value::EMPTY;
            };
            let Some(source_fn) = get_hit_header(
                &heap.objects,
                &heap.cells,
                &heap.values,
                heap.ics.entries[ic_base + source as usize],
                &receiver_header,
            ) else {
                return Value::EMPTY;
            };
            let Some((source_unit, source_plan)) = read_target(cx.static_code, heap, source_fn)
            else {
                return Value::EMPTY;
            };
            let target_end = base + target_call as usize + 1 + target_unit.register_count as usize;
            let source_end = base + source_call as usize + 1 + source_unit.register_count as usize;
            clear_end = end.max(target_end).max(source_end);
            if clear_end + SPAN > heap.vm.registers.len() {
                return Value::EMPTY;
            }
            let Some(target_ic_base) = target_unit.ic_base() else {
                return Value::EMPTY;
            };
            let Some(source_ic_base) = source_unit.ic_base() else {
                return Value::EMPTY;
            };
            let (target_val, source_val) = match (*target_plan, *source_plan) {
                (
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
                ) if t_op == s_op => {
                    let t_ic = target_ic_base as usize;
                    let s_ic = source_ic_base as usize;
                    let t_left_entry = heap.ics.entries[t_ic + t_left as usize];
                    let s_left_entry = heap.ics.entries[s_ic + s_left as usize];
                    let t_g_entry = heap.ics.entries[t_ic + t_global as usize];
                    let s_g_entry = heap.ics.entries[s_ic + s_global as usize];
                    let t_r_entry = heap.ics.entries[t_ic + t_right as usize];
                    let s_r_entry = heap.ics.entries[s_ic + s_right as usize];
                    let global_gen = heap.global_generation;
                    if t_left_entry.w0 == receiver_header.shape.0
                        && t_left_entry.w1 == NONE
                        && s_left_entry.w0 == receiver_header.shape.0
                        && s_left_entry.w1 == NONE
                        && t_left_entry.w2 == s_left_entry.w2
                        && t_g_entry.w0 == global_gen
                        && s_g_entry.w0 == global_gen
                        && t_g_entry.w1 == s_g_entry.w1
                        && t_g_entry.w3 == s_g_entry.w3
                    {
                        let g_start = heap.objects.get(t_g_entry.w3).slots_start;
                        let g_val = heap.values.get_at(g_start + t_g_entry.w1);
                        if let Some(g_obj) = g_val.as_object() {
                            let g_header = heap.objects.get(g_obj.0);
                            if t_r_entry.w0 == g_header.shape.0
                                && t_r_entry.w1 == NONE
                                && s_r_entry.w0 == g_header.shape.0
                                && s_r_entry.w1 == NONE
                                && t_r_entry.w2 == s_r_entry.w2
                            {
                                let left = heap
                                    .values
                                    .get_at(receiver_header.slots_start + t_left_entry.w2);
                                let right =
                                    heap.values.get_at(g_header.slots_start + t_r_entry.w2);
                                let Some(ord) = order(left, right) else {
                                    return Value::EMPTY;
                                };
                                let taken = JUMP_MASKS[t_op as usize] & ord != 0;
                                let t_site = if taken { t_taken } else { t_fallthrough };
                                let s_site = if taken { s_taken } else { s_fallthrough };
                                let Some(tv) = get_hit_header(
                                    &heap.objects,
                                    &heap.cells,
                                    &heap.values,
                                    heap.ics.entries[t_ic + t_site as usize],
                                    &receiver_header,
                                ) else {
                                    return Value::EMPTY;
                                };
                                let Some(sv) = get_hit_header(
                                    &heap.objects,
                                    &heap.cells,
                                    &heap.values,
                                    heap.ics.entries[s_ic + s_site as usize],
                                    &receiver_header,
                                ) else {
                                    return Value::EMPTY;
                                };
                                (tv, sv)
                            } else {
                                let Some(pair) = transfer_read_fallback(
                                    heap,
                                    t_ic,
                                    target_plan,
                                    s_ic,
                                    source_plan,
                                    receiver,
                                    &receiver_header,
                                ) else {
                                    return Value::EMPTY;
                                };
                                pair
                            }
                        } else {
                            let Some(pair) = transfer_read_fallback(
                                heap,
                                t_ic,
                                target_plan,
                                s_ic,
                                source_plan,
                                receiver,
                                &receiver_header,
                            ) else {
                                return Value::EMPTY;
                            };
                            pair
                        }
                    } else {
                        let Some(pair) = transfer_read_fallback(
                            heap,
                            t_ic,
                            target_plan,
                            s_ic,
                            source_plan,
                            receiver,
                            &receiver_header,
                        ) else {
                            return Value::EMPTY;
                        };
                        pair
                    }
                }
                _ => {
                    let Some(pair) = transfer_read_fallback(
                        heap,
                        target_ic_base as usize,
                        target_plan,
                        source_ic_base as usize,
                        source_plan,
                        receiver,
                        &receiver_header,
                    ) else {
                        return Value::EMPTY;
                    };
                    pair
                }
            };
            if target_val.as_object().is_none() {
                return Value::EMPTY;
            }
            let Some(value) = get(source_val, read) else {
                return Value::EMPTY;
            };
            if value.is_empty() {
                return Value::EMPTY;
            }
            let entry = heap.ics.entries[ic_base + write as usize];
            if !ic::set_hit(
                &mut heap.objects,
                &heap.cells,
                &mut heap.values,
                entry,
                target_val,
                value,
            ) {
                return Value::EMPTY;
            }
            let (target_hits, target_globals) = read_hits(target_plan);
            let (source_hits, source_globals) = read_hits(source_plan);
            global_hits = target_globals + source_globals;
            store_hit = true;
            polls = 3;
            (Value::UNDEFINED, 3 + target_hits + source_hits)
        }
        CallPlan::Delegate {
            base: receiver_base,
            receiver: receiver_site,
            method,
            call,
            argument,
            argc,
        } => {
            if heap.vm.poll <= 2 {
                return Value::EMPTY;
            }
            let Some(receiver) = get(reg(receiver_base), receiver_site) else {
                return Value::EMPTY;
            };
            let Some(receiver_id) = receiver.as_object() else {
                return Value::EMPTY;
            };
            let receiver_header = *heap.objects.get(receiver_id.0);
            let Some(function) = get_hit_header(
                &heap.objects,
                &heap.cells,
                &heap.values,
                heap.ics.entries[ic_base + method as usize],
                &receiver_header,
            ) else {
                return Value::EMPTY;
            };
            let Some((next, next_plan)) = read_target(cx.static_code, heap, function) else {
                return Value::EMPTY;
            };
            let next_end = base + call as usize + 1 + next.register_count as usize;
            clear_end = end.max(next_end);
            if clear_end + SPAN > heap.vm.registers.len() {
                return Value::EMPTY;
            }
            if next.has(flags::ARGUMENTS) && u16::from(argc) > next.parameter_count {
                return Value::EMPTY;
            }
            let Some(next_ic_base) = next.ic_base() else {
                return Value::EMPTY;
            };
            let value = delegated_read_header(
                heap,
                next_ic_base as usize,
                next_plan,
                receiver,
                &receiver_header,
                reg(argument),
                argc,
            );
            if value.is_empty() {
                return Value::EMPTY;
            }
            let (hits, globals) = read_hits(next_plan);
            global_hits = globals;
            polls = 2;
            (value, hits + 2)
        }
        CallPlan::BitTestOrCompare {
            base,
            left,
            left_global,
            right,
            right_global,
            op,
        } => {
            let receiver = reg(base);
            let left_entry = heap.ics.entries[ic_base + left as usize];
            if let Some(receiver_id) = receiver.as_object() {
                let receiver_header = heap.objects.get(receiver_id.0);
                let Some(left_i32) = get_hit_header(
                    &heap.objects,
                    &heap.cells,
                    &heap.values,
                    left_entry,
                    receiver_header,
                )
                .and_then(Value::as_int32) else {
                    return Value::EMPTY;
                };
                let Some(mask) = global(u16::from(left_global)).and_then(Value::as_int32) else {
                    return Value::EMPTY;
                };
                global_hits = 1;
                if left_i32 & mask != 0 {
                    (Value::TRUE, 1)
                } else {
                    let right_entry = heap.ics.entries[ic_base + right as usize];
                    let right_val = if right_entry.w0 == left_entry.w0
                        && left_entry.w1 == NONE
                        && right_entry.w1 == NONE
                        && right_entry.w2 == left_entry.w2
                    {
                        Value::int32(left_i32)
                    } else {
                        let Some(val) = get_hit_header(
                            &heap.objects,
                            &heap.cells,
                            &heap.values,
                            right_entry,
                            receiver_header,
                        ) else {
                            return Value::EMPTY;
                        };
                        val
                    };
                    let Some(other) = global(u16::from(right_global)) else {
                        return Value::EMPTY;
                    };
                    let Some(order) = order(right_val, other) else {
                        return Value::EMPTY;
                    };
                    global_hits = 2;
                    (Value::bool(JUMP_MASKS[op as usize] & order != 0), 2)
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
            base,
            read,
            global: site,
            op,
            write,
        } => {
            let receiver = reg(base);
            let Some(receiver_id) = receiver.as_object() else {
                return Value::EMPTY;
            };
            let header = *heap.objects.get(receiver_id.0);
            let Some(left) = get_hit_header(
                &heap.objects,
                &heap.cells,
                &heap.values,
                heap.ics.entries[ic_base + read as usize],
                &header,
            )
            .and_then(Value::as_int32) else {
                return Value::EMPTY;
            };
            let Some(right) = global(site).and_then(Value::as_int32) else {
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
            let entry = heap.ics.entries[ic_base + write as usize];
            if entry.w0 == header.shape.0 && entry.w1 == header.shape.0 {
                heap.values.set_at(header.slots_start + entry.w2, value);
            } else if !ic::set_hit(
                &mut heap.objects,
                &heap.cells,
                &mut heap.values,
                entry,
                receiver,
                value,
            ) {
                return Value::EMPTY;
            }
            global_hits = 1;
            store_hit = true;
            (Value::UNDEFINED, 1)
        }
        CallPlan::Field { base, site } => {
            let Some(value) = get(reg(base), site) else {
                return Value::EMPTY;
            };
            (value, 1)
        }
        CallPlan::Chain {
            base,
            first,
            second,
        } => {
            let Some(first) = get(reg(base), first) else {
                return Value::EMPTY;
            };
            let Some(value) = get(first, second) else {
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
            let Some(left) = get(reg(left), left_site) else {
                return Value::EMPTY;
            };
            let Some(right) = get(reg(right), right_site) else {
                return Value::EMPTY;
            };
            let Some(order) = order(left, right) else {
                return Value::EMPTY;
            };
            (Value::bool(JUMP_MASKS[op as usize] & order != 0), 2)
        }
        CallPlan::Element { base, site, index } => {
            let Some(receiver) = get(reg(base), site) else {
                return Value::EMPTY;
            };
            let (Some(object), Some(index)) = (receiver.as_object(), reg(index).as_int32()) else {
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
            let Some(left) = get(reg(left), left_site) else {
                return Value::EMPTY;
            };
            let entry = heap.ics.entries[ic_base + global as usize];
            if entry.w0 != heap.global_generation {
                return Value::EMPTY;
            }
            let start = heap.objects.get(entry.w3).slots_start;
            let global = heap.values.get_at(start + entry.w1);
            let Some(right) = get(global, right_site) else {
                return Value::EMPTY;
            };
            let Some(order) = order(left, right) else {
                return Value::EMPTY;
            };
            global_hits = 1;
            (Value::bool(JUMP_MASKS[op as usize] & order != 0), 2)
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
            let receiver = reg(base);
            if let Some(receiver_id) = receiver.as_object() {
                let receiver_header = heap.objects.get(receiver_id.0);
                let Some(left) = get_hit_header(
                    &heap.objects,
                    &heap.cells,
                    &heap.values,
                    heap.ics.entries[ic_base + left_site as usize],
                    receiver_header,
                ) else {
                    return Value::EMPTY;
                };
                let entry = heap.ics.entries[ic_base + global as usize];
                if entry.w0 != heap.global_generation {
                    return Value::EMPTY;
                }
                let start = heap.objects.get(entry.w3).slots_start;
                let global = heap.values.get_at(start + entry.w1);
                let Some(right) = get(global, right_site) else {
                    return Value::EMPTY;
                };
                let Some(order) = order(left, right) else {
                    return Value::EMPTY;
                };
                let site = if JUMP_MASKS[op as usize] & order != 0 {
                    taken
                } else {
                    fallthrough
                };
                let Some(value) = get_hit_header(
                    &heap.objects,
                    &heap.cells,
                    &heap.values,
                    heap.ics.entries[ic_base + site as usize],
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
        CallPlan::Store { base, value, site } => {
            let (object, value) = (reg(base), reg(value));
            let entry = heap.ics.entries[ic_base + site as usize];
            if !ic::set_hit(
                &mut heap.objects,
                &heap.cells,
                &mut heap.values,
                entry,
                object,
                value,
            ) {
                return Value::EMPTY;
            }
            store_hit = true;
            (Value::UNDEFINED, 0)
        }
        CallPlan::StoreConstant {
            base,
            site,
            op,
            imm,
        } => {
            let (object, value) = (reg(base), constant(op, imm));
            let entry = heap.ics.entries[ic_base + site as usize];
            if !ic::set_hit(
                &mut heap.objects,
                &heap.cells,
                &mut heap.values,
                entry,
                object,
                value,
            ) {
                return Value::EMPTY;
            }
            store_hit = true;
            (Value::UNDEFINED, 0)
        }
        CallPlan::GlobalStore {
            base,
            global,
            read_site,
            write_site,
        } => {
            let object = reg(base);
            let entry = heap.ics.entries[ic_base + global as usize];
            if entry.w0 != heap.global_generation {
                return Value::EMPTY;
            }
            let start = heap.objects.get(entry.w3).slots_start;
            let global = heap.values.get_at(start + entry.w1);
            let Some(value) = get(global, read_site) else {
                return Value::EMPTY;
            };
            let entry = heap.ics.entries[ic_base + write_site as usize];
            if !ic::set_hit(
                &mut heap.objects,
                &heap.cells,
                &mut heap.values,
                entry,
                object,
                value,
            ) {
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
    value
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
    let tv = delegated_read_header(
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
    let sv = delegated_read_header(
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
    let get = |site: u8| {
        ic::get_hit(
            &heap.objects,
            &heap.cells,
            &heap.values,
            &heap.strings,
            heap.ics.entries[ic_base + site as usize],
            receiver,
        )
    };
    let global = |site: u16| {
        let entry = heap.ics.entries[ic_base + site as usize];
        if entry.w0 != heap.global_generation {
            return None;
        }
        let start = heap.objects.get(entry.w3).slots_start;
        Some(heap.values.get_at(start + entry.w1))
    };
    let left_val = get(left).and_then(Value::as_int32)?;
    let mask = global(u16::from(left_global)).and_then(Value::as_int32)?;
    if left_val & mask != 0 {
        return Some((Value::TRUE, 1, 1));
    }
    let right_val = get(right)?;
    let other = global(u16::from(right_global))?;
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
    let get = |recv: Value, site: u8| {
        ic::get_hit(
            &heap.objects,
            &heap.cells,
            &heap.values,
            &heap.strings,
            heap.ics.entries[ic_base + site as usize],
            recv,
        )
    };
    let left = get(receiver, left_site)?;
    let entry = heap.ics.entries[ic_base + global_site as usize];
    if entry.w0 != heap.global_generation {
        return None;
    }
    let start = heap.objects.get(entry.w3).slots_start;
    let right = get(heap.values.get_at(start + entry.w1), right_site)?;
    let ord = order(left, right)?;
    let site = if JUMP_MASKS[op as usize] & ord != 0 {
        taken
    } else {
        fallthrough
    };
    get(receiver, site)
}

#[inline(always)]
fn delegated_read_header(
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
    let get = |receiver, site: u8| {
        ic::get_hit(
            &heap.objects,
            &heap.cells,
            &heap.values,
            &heap.strings,
            heap.ics.entries[ic_base + site as usize],
            receiver,
        )
    };
    let get_base = |base: u8, site: u8| {
        if base == 0 {
            get_hit_header(
                &heap.objects,
                &heap.cells,
                &heap.values,
                heap.ics.entries[ic_base + site as usize],
                this_header,
            )
        } else {
            get(reg(base), site)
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
            need!(get(first, second))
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
            let entry = heap.ics.entries[ic_base + global as usize];
            if entry.w0 != heap.global_generation {
                return Value::EMPTY;
            }
            let start = heap.objects.get(entry.w3).slots_start;
            let right = need!(get(heap.values.get_at(start + entry.w1), right_site));
            let order = need!(order(left, right));
            let site = if JUMP_MASKS[op as usize] & order != 0 {
                taken
            } else {
                fallthrough
            };
            need!(get_base(base, site))
        }
        _ => Value::EMPTY,
    }
}

#[inline(always)]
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
