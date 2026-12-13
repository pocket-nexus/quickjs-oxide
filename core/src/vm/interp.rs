//! The main loop: one `match` on the typed opcode, registers read as
//! `registers[base + r]`, inline `Int32` and double fast paths, and
//! `#[inline(never)]` slow paths in [`ops`] and [`property`]. Calls, returns
//! and `new` on bytecode functions stay in the loop; a throw unwinds through
//! the handler tables.

use alloc::rc::Rc;
use alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::cmp::Ordering;

use super::arguments;
use super::error::{self, ErrorKind};
use super::ic::{self, FIELD_NO_SITE, GLOBAL_NO_SITE, IcEntry, IcKind};
use super::native::{self, CallSite};
use super::number;
use super::ops::{self, Arith, Relation, Unary};
use super::property;
use super::regexp;
use super::typed;
use super::{Cx, Frame, SPAN, Throw, frame_flags};
use crate::builtins::Native;
use crate::bytecode::opcode::global as global_flags;
use crate::bytecode::{
    Capture, CodeStore, CodeUnit, CodeUnitId, Insn, Opcode, UnitRef, flags, perceus_call,
};
use crate::heap::Heap;
use crate::heap::arena::Arena;
use crate::heap::atom::PropertyKey;
use crate::heap::object::{FunctionRecord, NONE, ObjectHeader, ObjectKind};
use crate::heap::values::ValueHeap;
use crate::runtime::{Intrinsic, Names};
use crate::shape::PropertyFlags;
use crate::value::{BytecodeId, ObjectId, ScopeId, ShapeId, Value};

mod call_plan;

/// What a call's callee value is.
enum Callee {
    Bytecode(ObjectId, BytecodeId),
    Native(Native),
    NotCallable,
}

#[inline]
fn callee(heap: &Heap, value: Value) -> Callee {
    let Some(object) = value.as_object() else {
        return Callee::NotCallable;
    };
    if heap.object_kind(object) != ObjectKind::Function {
        return Callee::NotCallable;
    }
    let record = heap.function_record(object);
    if record.bytecode != NONE {
        Callee::Bytecode(object, BytecodeId(record.bytecode))
    } else {
        match Native::from_index(record.native) {
            Some(native) => Callee::Native(native),
            None => Callee::NotCallable,
        }
    }
}

/// Pushes a frame for a bytecode function whose window starts at `base`, where
/// `this` and `frame.argc` arguments already are. Clears the rest of the window
/// (missing parameters, locals, temporaries) and coerces a sloppy function's
/// `undefined` or `null` receiver to the global object. A function that reads
/// its actual arguments keeps the ones past its parameters above its registers,
/// where `NewArguments` and `Rest` find them.
#[inline]
fn enter(cx: &mut Cx<'_>, unit: &CodeUnit, frame: Frame) -> Result<(), Throw> {
    let this = cx.heap.vm.registers[frame.base as usize];
    enter_frame(cx, unit, &frame, this)
}

/// A call whose frame could not be entered (`throw`, a stack overflow): an
/// async function's call returns its promise rejected with it, as
/// QuickJS's `js_async_function_call` makes the promise before the body's
/// `JS_CallInternal` overflows. A tail call keeps the throw.
#[cold]
#[inline(never)]
fn entry_failed(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    throw: Throw,
    tail: bool,
) -> Result<Value, Throw> {
    if tail || !unit.has(flags::ASYNC) || unit.has(flags::GENERATOR) || !error::catchable(cx) {
        return Err(throw);
    }
    let mark = cx.heap.roots().mark();
    cx.heap.roots().push(throw.0);
    let promise = cx
        .ensure_intrinsic_throw(Intrinsic::PromisePrototype)
        .and_then(|prototype| super::jobs::new_promise(cx, prototype));
    cx.heap.roots().truncate(mark);
    let promise = promise?;
    super::jobs::reject_promise(cx, promise, throw.0);
    Ok(Value::object(promise))
}

/// Admit a non-allocating entry before preparing its registers. Keeping all
/// polling, growth and receiver allocation in the miss path avoids carrying
/// call operands through helpers that can mutate the whole execution context.
#[cfg_attr(not(debug_assertions), inline(always))]
fn prepare_frame(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    base: usize,
    argc: usize,
    this: Value,
    function: ObjectId,
) -> Result<u32, Throw> {
    let parameters = unit.parameter_count as usize;
    let end = base + unit.register_count as usize;
    let vm = &mut cx.heap.vm;
    if vm.poll > 1
        && end + SPAN <= vm.registers.len()
        && !(unit.has(flags::ARGUMENTS) && argc > parameters)
    {
        let receiver = if unit.has(flags::STRICT) || this.is_any_object() {
            this
        } else if this.is_undefined() || this.is_null() {
            Value::object(cx.realm.global())
        } else {
            return prepare_frame_slow(cx, unit, base, argc, this, function);
        };
        vm.poll -= 1;
        let first = base + 1 + argc.min(parameters);
        vm.registers[first..end].fill(Value::UNDEFINED);
        vm.registers[base] = receiver;
        return Ok(end as u32);
    }
    prepare_frame_slow(cx, unit, base, argc, this, function)
}

/// Prepares the window before publishing its frame. The ordinary call builds
/// its continuation only after these fallible operations have succeeded.
#[cold]
#[inline(never)]
fn prepare_frame_slow(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    base: usize,
    argc: usize,
    this: Value,
    function: ObjectId,
) -> Result<u32, Throw> {
    cx.heap.vm.registers[base] = this;
    let poll = &mut cx.heap.vm.poll;
    *poll -= 1;
    if *poll == 0 {
        error::poll_interrupts(cx)?;
    }
    let parameters = unit.parameter_count as usize;
    let registers_end = base + unit.register_count as usize;
    if unit.has(flags::ARGUMENTS) && argc > parameters {
        return prepare_extra_frame(cx, unit, base, argc, this, function);
    }
    if !cx.heap.vm.reserve(registers_end) {
        return Err(error::stack_overflow(cx));
    }
    initialize_window(
        cx,
        unit,
        base,
        argc.min(parameters),
        registers_end,
        registers_end,
        this,
        function,
    )?;
    Ok(registers_end as u32)
}

/// Only a function that reads its extra actual arguments needs to preserve
/// them above its registers. Ordinary entry neither computes nor moves them.
#[cold]
#[inline(never)]
fn prepare_extra_frame(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    base: usize,
    argc: usize,
    this: Value,
    function: ObjectId,
) -> Result<u32, Throw> {
    let parameters = unit.parameter_count as usize;
    let registers_end = base + unit.register_count as usize;
    let end = registers_end + argc - parameters;
    if !cx.heap.vm.reserve(end) {
        return Err(error::stack_overflow(cx));
    }
    keep_extra_arguments(cx, base + 1 + parameters..base + 1 + argc, registers_end);
    initialize_window(
        cx,
        unit,
        base,
        parameters,
        registers_end,
        end,
        this,
        function,
    )?;
    Ok(end as u32)
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[allow(clippy::too_many_arguments)]
fn initialize_window(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    base: usize,
    arguments: usize,
    registers_end: usize,
    root_end: usize,
    this: Value,
    function: ObjectId,
) -> Result<(), Throw> {
    let registers = &mut cx.heap.vm.registers;
    let first = base + 1 + arguments;
    registers[first..registers_end].fill(Value::UNDEFINED);
    if !unit.has(flags::STRICT) {
        if this.is_undefined() || this.is_null() {
            registers[base] = Value::object(cx.realm.global());
        } else if !this.is_any_object() {
            box_receiver(cx, base, root_end, function)?;
        }
    }
    Ok(())
}

#[cfg_attr(not(debug_assertions), inline(always))]
fn enter_frame(cx: &mut Cx<'_>, unit: &CodeUnit, frame: &Frame, this: Value) -> Result<(), Throw> {
    let end = prepare_frame(
        cx,
        unit,
        frame.base as usize,
        frame.argc as usize,
        this,
        frame.function,
    )?;
    cx.heap.vm.push_frame(*frame);
    cx.heap.vm.top = end;
    Ok(())
}

/// A sloppy function's primitive receiver becomes its wrapper object; the
/// window is rooted for the allocation.
#[cold]
#[inline(never)]
fn box_receiver(cx: &mut Cx<'_>, base: usize, end: usize, function: ObjectId) -> Result<(), Throw> {
    let top = cx.heap.vm.top;
    cx.heap.vm.top = top.max(end as u32);
    let this = cx.heap.vm.registers[base];
    // The callee's operand was replaced with its receiver, but the frame is
    // not published yet. Boxing may collect an otherwise temporary closure.
    let mark = cx.heap.roots().mark();
    cx.heap.roots().push(Value::object(function));
    let result = super::object::to_object(cx, this);
    cx.heap.roots().truncate(mark);
    cx.heap.vm.top = top;
    cx.heap.vm.registers[base] = Value::object(result?);
    Ok(())
}

/// Sets `top` for a frame that resumes after a return or an unwind. The
/// registers between the finished frame's end and the resuming frame's are
/// dead (they lie above the call's base) but were not roots while the frame
/// ran, so a collection since may have freed what they name: the part at or
/// above `stale_from` is cleared before it becomes roots again.
#[inline]
fn raise_top(cx: &mut Cx<'_>, end: u32) {
    let vm = &mut cx.heap.vm;
    if end > vm.top && vm.stale_from < end {
        let from = vm.top.max(vm.stale_from);
        clear_registers(cx, from as usize..end as usize);
        cx.heap.vm.stale_from = end;
    }
    cx.heap.vm.top = end;
}

#[inline(never)]
fn clear_registers(cx: &mut Cx<'_>, range: core::ops::Range<usize>) {
    cx.heap.vm.registers[range].fill(Value::UNDEFINED);
}

/// Moves the arguments past a function's parameters above its registers.
#[cold]
#[inline(never)]
fn keep_extra_arguments(cx: &mut Cx<'_>, extras: core::ops::Range<usize>, to: usize) {
    cx.heap.vm.registers.copy_within(extras, to);
}

/// The end of a frame's registers: its window, plus the extra arguments a
/// function that reads them keeps above it.
#[inline]
pub(super) fn frame_end(frame: &Frame, unit: &CodeUnit) -> u32 {
    let mut end = frame.base + u32::from(unit.register_count);
    if unit.has(flags::ARGUMENTS) {
        end += frame.argc.saturating_sub(u32::from(unit.parameter_count));
    }
    end
}

/// The opcodes that no hot path runs: accessor and spill-scope accesses,
/// `arguments`, rest parameters, `new.target`, regular-expression literals,
/// `for-in` setup, spread elements and unsupported constructs. Kept out of the
/// loop, which they would otherwise grow past its size gate; each writes its
/// own result register.
#[inline(never)]
fn rare_op(cx: &mut Cx<'_>, unit: &CodeUnit, insn: Insn) -> Result<(), Throw> {
    let frame_copy = top_frame(&cx.heap.vm.frames);
    let frame = &frame_copy;
    let base = frame.base as usize;
    let reg = |cx: &Cx<'_>, register: u8| cx.heap.vm.registers[base + register as usize];
    let (register, value) = match insn.op {
        Opcode::NewSpill => (insn.a, new_spill(cx, insn.imm)?),
        Opcode::ClearCell => {
            let cell = checked_scope(cx, reg(cx, insn.a), 0)?;
            cx.heap.scope_set(cell, 0, 0, Value::EMPTY);
            return Ok(());
        }
        Opcode::CloseCell => {
            let old = checked_scope(cx, reg(cx, insn.a), 0)?;
            let value = cx.heap.scope_get(old, 0, 0);
            (insn.a, new_cell(cx, value)?)
        }
        Opcode::DefineField => {
            let (object, value) = (reg(cx, insn.a), reg(cx, insn.b));
            let Some(object) = object.as_object() else {
                return Err(invalid_bytecode_operand(cx, "expected an object"));
            };
            property::define(cx, object, insn.key(), value)?;
            return Ok(());
        }
        Opcode::DefineElem => {
            let (object, key, value) = (reg(cx, insn.a), reg(cx, insn.b), reg(cx, insn.c));
            let Some(object) = object.as_object() else {
                return Err(invalid_bytecode_operand(cx, "expected an object"));
            };
            let key = ops::to_property_key(cx, key)?;
            property::define(cx, object, key, value)?;
            return Ok(());
        }
        Opcode::LoadSlot => {
            let spill = checked_scope(cx, reg(cx, insn.b), insn.imm)?;
            (insn.a, cx.heap.scope_get(spill, 0, insn.imm))
        }
        Opcode::StoreSlot => {
            let (value, spill) = (
                reg(cx, insn.a),
                checked_scope(cx, reg(cx, insn.b), insn.imm)?,
            );
            cx.heap.scope_set(spill, 0, insn.imm, value);
            return Ok(());
        }
        Opcode::NewArguments => {
            let mapped = insn.imm != 0;
            (insn.a, arguments::new_arguments(cx, frame, unit, mapped)?)
        }
        Opcode::Rest => (insn.a, arguments::rest(cx, frame, unit, insn.imm as usize)?),
        Opcode::NewRegExp => (insn.a, regexp::new_regexp(cx, frame.bytecode, insn.imm)?),
        Opcode::NewArrayK => (insn.a, new_array_constants(cx, frame.bytecode, insn)?),
        Opcode::NewObjectLit => (insn.a, new_object_literal(cx, frame, unit, insn)?),
        Opcode::ReuseObjectLit => (insn.a, reuse_object_literal(cx, frame, unit, insn)?),
        Opcode::ReuseSpreadLit => (insn.a, reuse_spread_literal(cx, frame, unit, insn)?),
        Opcode::IsUniqueSpread => (insn.a, Value::bool(is_unique_spread(cx, reg(cx, insn.b)))),
        Opcode::MoveUnique => {
            let value = reg(cx, insn.b);
            if insn.a != insn.b {
                cx.heap.vm.registers[base + insn.b as usize] = Value::UNDEFINED;
            }
            (insn.a, value)
        }
        Opcode::DropReg => {
            let value = reg(cx, insn.a);
            cx.heap.vm.registers[base + insn.a as usize] = Value::UNDEFINED;
            #[cfg(feature = "perceus-stats")]
            {
                cx.heap.perceus_stats.drop_reg_calls += 1;
            }
            cx.heap.drop_perceus_value(value);
            return Ok(());
        }
        Opcode::EscapeReg => {
            let value = reg(cx, insn.a);
            cx.heap.saturate_value_rc(value);
            return Ok(());
        }
        Opcode::InitField => {
            let object = reg(cx, insn.a);
            let value = reg(cx, insn.b);
            let Some(id) = object.as_object() else {
                return Err(invalid_bytecode_operand(cx, "expected a literal object"));
            };
            if cx.heap.is_unique_value(value) {
                if crate::heap::arena::is_unique_rc(cx.heap.objects.rc(id.0)) {
                    cx.heap.objects.mark_unique_parent(id.0);
                } else {
                    cx.heap.saturate_value_rc(value);
                }
            }
            let slot = u32::from(insn.c);
            if cx.heap.shape(cx.heap.shape_of(id)).width > slot {
                cx.heap.set_slot(id, slot, value);
            } else {
                property::define(cx, id, insn.key(), value)?;
            }
            (insn.a, object)
        }
        Opcode::FinishObjectLit => {
            let value = reg(cx, insn.a);
            let Some(object) = value.as_object() else {
                return Err(invalid_bytecode_operand(cx, "expected a literal object"));
            };
            let creator = unit.code[insn.imm as usize];
            let site = unit.ic_base as usize + creator.c as usize;
            let shape = cx.heap.shape_of(object).index();
            if creator.c == FIELD_NO_SITE || cx.heap.ics.entry(site).w0 != shape {
                let filled = creator.c != FIELD_NO_SITE
                    && cx.heap.ics.record(
                        site,
                        IcEntry {
                            w0: shape,
                            w1: NONE,
                            w2: NONE,
                            w3: NONE,
                        },
                    );
                cx.heap.ics.count_miss(site, filled);
            }
            (insn.a, value)
        }
        Opcode::ForInStart => {
            let value = reg(cx, insn.b);
            (insn.a, property::for_in_start(cx, value)?)
        }
        Opcode::AppendSpread => {
            let (array, index, source) = (reg(cx, insn.a), reg(cx, insn.b), reg(cx, insn.c));
            (insn.b, arguments::append_spread(cx, array, index, source)?)
        }
        Opcode::CheckCtor => {
            if reg(cx, insn.a).is_undefined() {
                return Err(error::type_error(
                    cx,
                    "class constructors must be invoked with 'new'",
                ));
            }
            return Ok(());
        }
        Opcode::ToObject => {
            let value = reg(cx, insn.b);
            if value.as_struct().is_some() {
                (insn.a, value)
            } else {
                let object = super::object::to_object(cx, value)?;
                (insn.a, Value::object(object))
            }
        }
        Opcode::SetProto => {
            let (object, prototype) = (reg(cx, insn.a), reg(cx, insn.b));
            let Some(object) = object.as_object() else {
                return Err(invalid_bytecode_operand(cx, "expected an object"));
            };
            if prototype.is_any_object() || prototype.is_null() {
                super::object::ordinary_set_prototype_of(cx, object, prototype)?;
            }
            return Ok(());
        }
        Opcode::DefineMethod => {
            let (object, function) = (reg(cx, insn.a), reg(cx, insn.b));
            let Some(object) = object.as_object() else {
                return Err(invalid_bytecode_operand(cx, "expected an object"));
            };
            return define_method(cx, object, insn.key(), function, u32::from(insn.c));
        }
        Opcode::DefineMethodComputed => {
            let (object, key, function) = (reg(cx, insn.a), reg(cx, insn.b), reg(cx, insn.c));
            let Some(object) = object.as_object() else {
                return Err(invalid_bytecode_operand(cx, "expected an object"));
            };
            let key = ops::to_property_key(cx, key)?;
            return define_method(cx, object, key, function, insn.imm);
        }
        Opcode::SetFunctionName => {
            let (function, key) = (reg(cx, insn.a), reg(cx, insn.b));
            let Some(function) = function.as_object() else {
                return Ok(());
            };
            let key = ops::to_property_key(cx, key)?;
            return set_function_name(cx, function, key, "", false);
        }
        Opcode::ThrowType => {
            let message = property::key_text(cx.heap, insn.key());
            return Err(error::type_error(cx, &message));
        }
        Opcode::ThrowReference => {
            let message = property::key_text(cx.heap, insn.key());
            return Err(error::throw(cx, ErrorKind::Reference, &message));
        }
        Opcode::ImportCall => {
            let (specifier, options) = (reg(cx, insn.b), reg(cx, insn.c));
            (
                insn.a,
                super::module::import(cx, frame.function, specifier, options)?,
            )
        }
        Opcode::ConcatN => {
            let operands = base + insn.b as usize..base + (insn.b as u32 + insn.imm) as usize;
            let (value, fresh) = match ops::join_short_strings(cx.heap, operands.clone()) {
                Some(result) => (result.map_err(|error| error::heap_error(cx, error))?, true),
                None => {
                    let operands = cx.heap.vm.registers[operands].to_vec();
                    ops::concat_n(cx, &operands)?
                }
            };
            if insn.c != 0
                && fresh
                && let Some(sid) = value.as_string()
                && !cx.heap.strings.get(sid.0).is_atom
            {
                cx.heap.strings.set_unique_rc(sid.0);
            }
            (insn.a, value)
        }
        Opcode::LoadHomeObject => {
            let home = cx.heap.function_record(frame.function).home_object;
            let home = if home == NONE {
                Value::UNDEFINED
            } else {
                Value::object(ObjectId(home))
            };
            (insn.a, home)
        }
        Opcode::ReusePackedStruct => {
            if let Some(val) = super::packed_op::try_fast_reuse_packed(cx, frame, insn) {
                (insn.a, val)
            } else {
                return super::packed_op::packed_op(cx, frame, unit, insn);
            }
        }
        Opcode::NewPackedStruct
        | Opcode::GetPackedSlot
        | Opcode::SetPackedSlot
        | Opcode::TakeUniqueSlot
        | Opcode::TakeUniqueElem
        | Opcode::ReuseArrayWith
        | Opcode::ReuseArrayOp
        | Opcode::IsUniqueFieldSpread => {
            return super::packed_op::packed_op(cx, frame, unit, insn);
        }
        _ => unreachable!("{} is not a rare form", insn.op.name()),
    };
    cx.heap.vm.registers[base + register as usize] = value;
    Ok(())
}

/// `DefineMethod`: a method, getter or setter of a literal or a class,
/// with `object` as its home object and its name from the key.
#[inline(never)]
pub(super) fn define_method(
    cx: &mut Cx<'_>,
    object: ObjectId,
    key: PropertyKey,
    function: Value,
    method_flags: u32,
) -> Result<(), Throw> {
    use crate::bytecode::opcode::method;
    let Some(function_object) = function.as_object() else {
        return Err(invalid_bytecode_operand(cx, "expected a method closure"));
    };
    if cx.heap.object_kind(function_object) == ObjectKind::Function {
        cx.heap.function_record_mut(function_object).home_object = object.index();
    }
    let prefix = if method_flags & method::GETTER != 0 {
        "get "
    } else if method_flags & method::SETTER != 0 {
        "set "
    } else {
        ""
    };
    set_function_name(cx, function_object, key, prefix, true)?;
    let enumerable = method_flags & method::ENUMERABLE != 0;
    let descriptor = if method_flags & method::GETTER != 0 {
        super::object::Descriptor {
            get: Some(function),
            enumerable: Some(enumerable),
            configurable: Some(true),
            ..Default::default()
        }
    } else if method_flags & method::SETTER != 0 {
        super::object::Descriptor {
            set: Some(function),
            enumerable: Some(enumerable),
            configurable: Some(true),
            ..Default::default()
        }
    } else {
        super::object::Descriptor::data(function, true, enumerable, true)
    };
    super::object::define_property_or_throw(cx, object, key, &descriptor)
}

/// `SetFunctionName(function, key, prefix)`: the key's text (a symbol's
/// description in brackets) after `prefix`. Unless `always`, only a
/// function whose `name` is absent or empty is named.
#[inline(never)]
pub(crate) fn set_function_name(
    cx: &mut Cx<'_>,
    function: ObjectId,
    key: PropertyKey,
    prefix: &str,
    always: bool,
) -> Result<(), Throw> {
    if cx.heap.is_pending_closure(function) {
        // A unit named where its closure is created already holds the name:
        // a named function keeps it unless `always`, and a method's is its
        // key.
        let bytecode = cx.heap.function_bytecode(function).expect("a closure");
        let pending = cx.unit(cx.heap.bytecode_unit(bytecode)).name_atom;
        match pending {
            Some(name) if !always && cx.heap.string_len(name) > 0 => return Ok(()),
            Some(name) if prefix.is_empty() && key == PropertyKey::atom(name) => return Ok(()),
            _ => super::object::materialize(cx, function)?,
        }
    }
    let names = cx.realm.names;
    let name_key = Names::key(names.name);
    // The common case: an anonymous closure named by an atom. Its own
    // `name` slot holds the empty atom with the attributes the definition
    // gives, so the slot takes the atom as is.
    if prefix.is_empty()
        && let crate::heap::atom::KeyKind::String(id) = key.kind()
        && let Some((slot, flags)) = cx.heap.lookup_own(function, name_key)
        && flags == PropertyFlags::data(false, false, true)
        && cx.heap.get_slot(function, slot) == Value::string(names.empty)
    {
        cx.heap.set_slot(function, slot, Value::string(id));
        return Ok(());
    }
    if !always {
        match super::object::ordinary_get_own(cx, function, name_key) {
            None => {}
            Some(descriptor)
                if descriptor
                    .value
                    .and_then(Value::as_string)
                    .is_some_and(|name| cx.heap.string_len(name) == 0) => {}
            Some(_) => return Ok(()),
        }
    }
    let mut text: Vec<u16> = prefix.encode_utf16().collect();
    match key.kind() {
        crate::heap::atom::KeyKind::Index(index) => text.extend(index.to_string().encode_utf16()),
        crate::heap::atom::KeyKind::String(id) => text.extend(cx.heap.string(id).repr().units()),
        crate::heap::atom::KeyKind::Symbol(symbol) => {
            if let Some(description) = cx.heap.symbol_description(symbol) {
                text.push(u16::from(b'['));
                text.extend(cx.heap.string(description).repr().units());
                text.push(u16::from(b']'));
            }
        }
    }
    let name = crate::builtins::string_units(cx, &text)?;
    let mark = cx.heap.roots().mark();
    cx.heap.roots().push(name);
    let descriptor = super::object::Descriptor::data(name, false, false, true);
    let result = super::object::define_property_or_throw(cx, function, name_key, &descriptor);
    cx.heap.roots().truncate(mark);
    result
}

/// Rewrites a call of `Function.prototype.call` or `apply`: the receiver
/// `function` becomes the callee, the window moves onto the `thisArg`, and
/// `apply`'s list replaces it from the next register. Repeats while the new
/// callee is one of the two. Returns the callee, the window, `this`, the
/// argument count, and for a bytecode callee the frame flag recording what it
/// went through: `VIA_CALL` or `VIA_APPLY` for one, the side table
/// (`VIA_CHAIN`) for a chain. A native callee finds them in `ViaCalls::calls`.
#[inline(never)]
#[allow(clippy::type_complexity)]
fn rewrite_call(
    cx: &mut Cx<'_>,
    base: usize,
    mut window: usize,
    mut function: Value,
    mut this: Value,
    mut argc: usize,
) -> Result<(Callee, Value, usize, Value, usize, u8), Throw> {
    // The first `call` or `apply` stays local: the common rewrite records
    // nothing on the heap.
    let mut first = (Value::UNDEFINED, 0);
    let mut count = 0usize;
    loop {
        let target = callee(cx.heap, function);
        let Callee::Native(native @ (Native::FunctionCall | Native::FunctionApply)) = target else {
            match target {
                Callee::Bytecode(..) if count == 1 => {
                    return Ok((target, function, window, this, argc, first.1));
                }
                Callee::Bytecode(..) => {
                    super::via::enter_bytecode(cx);
                    return Ok((target, function, window, this, argc, frame_flags::VIA_CHAIN));
                }
                // A frameless native lists nothing; `call_other` lists them
                // while anything else runs.
                Callee::Native(native) if native.frameless() => super::via::abandon(cx),
                _ if count == 1 => super::via::begin(cx, first.0),
                _ => {}
            }
            return Ok((target, function, window, this, argc, 0));
        };
        match count {
            0 => {
                let flag = if native == Native::FunctionCall {
                    frame_flags::VIA_CALL
                } else {
                    frame_flags::VIA_APPLY
                };
                first = (function, flag);
            }
            1 => {
                super::via::begin(cx, first.0);
                super::via::record(cx, function);
            }
            _ => super::via::record(cx, function),
        }
        count += 1;
        let apply = function;
        function = this;
        window += 1;
        let at = base + window;
        let result = if native == Native::FunctionCall {
            arguments::call_window(cx, at, argc)
        } else {
            // A throw reading the list lists `apply` in the backtrace.
            cx.heap.vm.natives.push(super::NativeSite {
                depth: cx.heap.vm.frames.len() as u32,
                pc: super::NO_PC,
                callee: apply,
            });
            let result = arguments::apply_window(cx, at, argc);
            cx.heap.vm.natives.pop();
            result
        };
        argc = result.inspect_err(|_| super::via::abandon(cx))?;
        this = cx.heap.vm.registers[at];
    }
}

/// Calls a native with its `this` in register `at` and its arguments after
/// it. The arguments may reach past the caller's registers (an `apply`), so
/// they are made roots for the call; the caller restores `top`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn call_native(
    cx: &mut Cx<'_>,
    native: Native,
    at: usize,
    this: Value,
    argc: usize,
    construct: bool,
    function: Value,
    new_target: Value,
) -> Result<Value, Throw> {
    // A construction's window holds new.target in its first register;
    // a native constructor reads it from the site instead.
    cx.heap.vm.registers[at] = this;
    let end = (at + 1 + argc) as u32;
    cx.heap.vm.top = cx.heap.vm.top.max(end);
    native::call(
        cx,
        native,
        CallSite {
            this: at,
            args: at + 1,
            argc,
            construct,
            function,
            new_target,
        },
    )
}

/// A construction's receiver and `new.target` for a bytecode callee: a derived
/// constructor starts without one. `site` is the `New` instruction's cache,
/// used only when `new.target` is the callee.
#[inline(never)]
fn construct_this(
    cx: &mut Cx<'_>,
    object: ObjectId,
    function: Value,
    unit: &CodeUnit,
    at: usize,
    site: Option<usize>,
) -> Result<(Value, Value), Throw> {
    if !unit.has(flags::CONSTRUCTOR) {
        return Err(error::not_a_constructor(cx, function));
    }
    let new_target = cx.heap.vm.registers[at];
    if unit.has(flags::DERIVED) {
        return Ok((Value::UNDEFINED, new_target));
    }
    let site = site.filter(|_| new_target == function);
    let receiver = construct_receiver(cx, object, new_target, unit.this_slots, site)?;
    Ok((receiver, new_target))
}

/// `ToPropertyKeyOf`'s conversion of an object key: a `null` or
/// `undefined` base throws first, with QuickJS's `OP_get_array_el3`
/// message.
#[inline(never)]
fn to_property_key_of(cx: &mut Cx<'_>, key: Value, base: Value) -> Result<PropertyKey, Throw> {
    if base.is_null() || base.is_undefined() {
        return Err(error::type_error(cx, "value has no property"));
    }
    ops::to_property_key(cx, key)
}

/// A call or construction from the loop of a callee that is not bytecode:
/// a native, an exotic callable, or neither.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn call_other(
    cx: &mut Cx<'_>,
    target: Callee,
    function: Value,
    at: usize,
    this: Value,
    argc: usize,
    construct: bool,
    pc: usize,
) -> Result<Value, Throw> {
    let new_target = if construct {
        cx.heap.vm.registers[at]
    } else {
        Value::UNDEFINED
    };
    match target {
        Callee::Native(native) if native.frameless() && !construct => {
            call_native(cx, native, at, this, argc, construct, function, new_target)
        }
        Callee::Native(native) if !construct || native.is_constructor() => {
            // Reached through a rewritten `call` or `apply`: those natives
            // are listed below this one.
            let via = super::via::list(cx, pc);
            let site = super::NativeSite {
                depth: cx.heap.vm.frames.len() as u32,
                pc: pc as u32,
                callee: function,
            };
            cx.heap.vm.natives.push(site);
            let result = call_native(cx, native, at, this, argc, construct, function, new_target);
            cx.heap.vm.natives.pop();
            super::via::unlist(cx, via);
            result
        }
        Callee::Native(_) => Err(error::not_a_constructor(cx, function)),
        _ => {
            let callable = function.as_object().is_some_and(|object| {
                let flag = if construct {
                    crate::heap::object::flags::CONSTRUCTOR
                } else {
                    crate::heap::object::flags::CALLABLE
                };
                // QuickJS enters any proxy, which reports a non-callable
                // target after reading its `apply` trap.
                cx.heap.header(object).has(flag)
                    || (!construct && cx.heap.object_kind(object) == ObjectKind::Proxy)
            });
            if !callable {
                if construct {
                    return Err(construct_failure(cx, function, pc));
                }
                let via = super::via::list(cx, pc);
                let throw = error::type_error(cx, "not a function");
                super::via::unlist(cx, via);
                return Err(throw);
            }
            let via = super::via::list(cx, pc);
            let result = call_exotic(cx, function, at, this, argc, construct, new_target);
            super::via::unlist(cx, via);
            result
        }
    }
}

/// `new function(…)` from the loop at `pc` on a value that is not a
/// constructor: QuickJS's `JS_CallConstructor` message, except that a
/// spread `new` of a non-function goes through `apply`'s `not a function`.
#[cold]
#[inline(never)]
fn construct_failure(cx: &mut Cx<'_>, function: Value, pc: usize) -> Throw {
    let frame = *cx.heap.vm.frames.last().expect("a frame");
    let spread = cx.unit(frame.unit).code.get(pc).map(|insn| insn.op) == Some(Opcode::NewSpread);
    if spread && !ops::is_callable(cx.heap, function) {
        return error::type_error(cx, "not a function");
    }
    error::construct_error(cx, function)
}

/// A call or construction of a callable that is neither bytecode nor a
/// native (a bound function or a proxy), from the loop: the arguments are
/// copied out of the window and the callee runs through the re-entrant
/// entry points.
#[cold]
#[inline(never)]
fn call_exotic(
    cx: &mut Cx<'_>,
    function: Value,
    at: usize,
    this: Value,
    argc: usize,
    construct: bool,
    new_target: Value,
) -> Result<Value, Throw> {
    let end = (at + 1 + argc) as u32;
    cx.heap.vm.top = cx.heap.vm.top.max(end);
    let args: Vec<Value> = cx.heap.vm.registers[at + 1..at + 1 + argc].to_vec();
    if construct {
        super::construct(cx, function, &args, new_target)
    } else {
        super::call(cx, function, this, &args)
    }
}

/// How entering a bytecode callee from the loop ended.
enum Entry {
    /// Its frame is on top.
    Entered,
    /// Creating the receiver of a construction threw, at the call.
    Threw(Throw),
    /// Entering the frame failed: [`entry_failed`]'s result for the call.
    Failed(Result<Value, Throw>),
}

/// Enters `frame` over `unit` for a call from the loop: for a construction
/// (its frame flags say so), the receiver first; `site` is the `New` cache.
#[cfg_attr(not(debug_assertions), inline(always))]
fn enter_callee<const CONSTRUCT: bool, const TAIL: bool>(
    cx: &mut Cx<'_>,
    unit: &CodeUnit,
    frame: &Frame,
    function: Value,
    mut this: Value,
    site: Option<usize>,
) -> Entry {
    let at = frame.base as usize;
    let mut new_target = Value::UNDEFINED;
    if CONSTRUCT {
        match construct_this(cx, frame.function, function, unit, at, site) {
            Ok(pair) => (this, new_target) = pair,
            Err(throw) => return Entry::Threw(throw),
        }
    }
    if let Err(throw) = enter_frame(cx, unit, frame, this) {
        return Entry::Failed(entry_failed(cx, unit, throw, TAIL));
    }
    if CONSTRUCT {
        write_new_target(cx, at, unit, new_target);
    }
    Entry::Entered
}

/// Writes `new.target` into the register a unit that reads it reserves: its
/// first local, right after the parameters.
#[inline]
fn write_new_target(cx: &mut Cx<'_>, base: usize, unit: &CodeUnit, new_target: Value) {
    if unit.has(flags::NEW_TARGET) {
        cx.heap.vm.registers[base + 1 + unit.parameter_count as usize] = new_target;
    }
}

/// Runs `function` with `this` in `registers[base]` and `argc` arguments
/// after it; [`super::call`] put them there.
pub(super) fn call_from_rust(
    cx: &mut Cx<'_>,
    function: Value,
    base: usize,
    argc: usize,
) -> Result<Value, Throw> {
    if cx.heap.vm.non_retaining_depth != 0 {
        return Err(error::type_error(
            cx,
            "non-retaining host function must not re-enter JavaScript",
        ));
    }
    match callee(cx.heap, function) {
        Callee::Bytecode(object, bytecode) => {
            cx.heap.vm.frameless_native = false;
            let unit_id = cx.heap.bytecode_unit(bytecode);
            let unit = cx.unit(unit_id);
            let frame = Frame {
                unit: unit_id,
                function: object,
                bytecode,
                base: base as u32,
                return_pc: 0,
                return_dst: 0,
                argc: argc as u32,
                flags: frame_flags::ENTRY,
            };
            if !cx.heap.vm.enter_native() {
                return Err(error::stack_overflow(cx));
            }
            let result = match enter(cx, &unit, frame) {
                Ok(()) => run(cx),
                Err(throw) => entry_failed(cx, &unit, throw, false),
            };
            cx.heap.vm.leave_native();
            result
        }
        Callee::Native(native) => native_from_rust(
            cx,
            native,
            CallSite {
                this: base,
                args: base + 1,
                argc,
                construct: false,
                function,
                new_target: Value::UNDEFINED,
            },
        ),
        Callee::NotCallable => {
            cx.heap.vm.frameless_native = false;
            call_exotic_from_rust(cx, function, base, argc)
        }
    }
}

pub(super) fn call_linear_from_rust(
    cx: &mut Cx<'_>,
    function: Value,
    base: usize,
    argc: usize,
) -> Result<Value, Throw> {
    if cx.heap.vm.non_retaining_depth != 0 {
        if argc >= 1 {
            let leftover = cx.heap.vm.registers[base + 1];
            cx.heap.vm.registers[base + 1] = Value::UNDEFINED;
            cx.heap.drop_perceus_value(leftover);
        }
        return Err(error::type_error(
            cx,
            "non-retaining host function must not re-enter JavaScript",
        ));
    }
    match callee(cx.heap, function) {
        Callee::Bytecode(object, bytecode) => {
            cx.heap.vm.frameless_native = false;
            let unit_id = cx.heap.bytecode_unit(bytecode);
            let unit = cx.unit(unit_id);
            let perceus_unique = argc >= 1
                && unit.has(flags::PERCEUS_UNIQUE)
                && cx.heap.function_record(object).fields == NONE;
            let tree_param0 =
                (unit.perceus_flags & crate::bytecode::perceus_flags::TREE_PARAM0) != 0;
            let arg0 = cx.heap.vm.registers[base + 1];
            let linear_ok =
                perceus_unique && (tree_param0 || !cx.heap.is_unique_parent_value(arg0));
            let mut flags = frame_flags::ENTRY;
            if linear_ok {
                flags |= frame_flags::PERCEUS_CALL;
            } else {
                cx.heap.saturate_value_rc(arg0);
            }
            let frame = Frame {
                unit: unit_id,
                function: object,
                bytecode,
                base: base as u32,
                return_pc: 0,
                return_dst: 0,
                argc: argc as u32,
                flags,
            };
            if !cx.heap.vm.enter_native() {
                if linear_ok {
                    let leftover = cx.heap.vm.registers[base + 1];
                    cx.heap.vm.registers[base + 1] = Value::UNDEFINED;
                    cx.heap.drop_perceus_value(leftover);
                }
                return Err(error::stack_overflow(cx));
            }
            let result = match enter(cx, &unit, frame) {
                Ok(()) => run(cx),
                Err(throw) => {
                    if linear_ok {
                        let leftover = cx.heap.vm.registers[base + 1];
                        cx.heap.vm.registers[base + 1] = Value::UNDEFINED;
                        if leftover != throw.0 {
                            cx.heap.drop_perceus_value(leftover);
                        }
                    }
                    entry_failed(cx, &unit, throw, false)
                }
            };
            cx.heap.vm.leave_native();
            result
        }
        _ => {
            if argc >= 1 {
                let arg0 = cx.heap.vm.registers[base + 1];
                cx.heap.saturate_value_rc(arg0);
            }
            call_from_rust(cx, function, base, argc)
        }
    }
}

pub(super) fn call_borrow_from_rust(
    cx: &mut Cx<'_>,
    function: Value,
    base: usize,
    argc: usize,
) -> Result<Value, Throw> {
    if cx.heap.vm.non_retaining_depth != 0 {
        if argc >= 1 {
            cx.heap.vm.registers[base + 1] = Value::UNDEFINED;
        }
        return Err(error::type_error(
            cx,
            "non-retaining host function must not re-enter JavaScript",
        ));
    }
    match callee(cx.heap, function) {
        Callee::Bytecode(object, bytecode) => {
            cx.heap.vm.frameless_native = false;
            let unit_id = cx.heap.bytecode_unit(bytecode);
            let unit = cx.unit(unit_id);
            let arg0 = cx.heap.vm.registers[base + 1];
            let borrow_arg0 = argc >= 1
                && (unit.borrow_args & 1) != 0
                && cx.heap.function_record(object).fields == NONE;
            let tree_borrow =
                (unit.perceus_flags & crate::bytecode::perceus_flags::TREE_BORROW) != 0;
            let borrow_ok = borrow_arg0 && (tree_borrow || !cx.heap.is_unique_parent_value(arg0));
            let mut flags = frame_flags::ENTRY;
            if borrow_ok {
                flags |= frame_flags::PERCEUS_BORROW;
            } else {
                cx.heap.saturate_value_rc(arg0);
            }
            let frame = Frame {
                unit: unit_id,
                function: object,
                bytecode,
                base: base as u32,
                return_pc: 0,
                return_dst: 0,
                argc: argc as u32,
                flags,
            };
            if !cx.heap.vm.enter_native() {
                cx.heap.vm.registers[base + 1] = Value::UNDEFINED;
                return Err(error::stack_overflow(cx));
            }
            let result = match enter(cx, &unit, frame) {
                Ok(()) => run(cx),
                Err(throw) => {
                    cx.heap.vm.registers[base + 1] = Value::UNDEFINED;
                    entry_failed(cx, &unit, throw, false)
                }
            };
            cx.heap.vm.leave_native();
            result
        }
        Callee::Native(Native::HostFunction)
            if native::is_non_retaining_host_fn(cx.heap, function) =>
        {
            let res = call_from_rust(cx, function, base, argc);
            if argc >= 1 {
                cx.heap.vm.registers[base + 1] = Value::UNDEFINED;
            }
            res
        }
        _ => {
            if argc >= 1 {
                let arg0 = cx.heap.vm.registers[base + 1];
                cx.heap.saturate_value_rc(arg0);
            }
            call_from_rust(cx, function, base, argc)
        }
    }
}

/// A native called from Rust: running, it is listed in a backtrace (QuickJS
/// gives every C function call a stack frame).
#[inline(never)]
fn native_from_rust(cx: &mut Cx<'_>, native: Native, site: CallSite) -> Result<Value, Throw> {
    if core::mem::take(&mut cx.heap.vm.frameless_native) || native.frameless() {
        return native::call(cx, native, site);
    }
    cx.heap.vm.natives.push(super::NativeSite {
        depth: cx.heap.vm.frames.len() as u32,
        pc: super::NO_PC,
        callee: site.function,
    });
    let result = native::call(cx, native, site);
    cx.heap.vm.natives.pop();
    result
}

/// [`call_from_rust`] for a bound function or a callable proxy.
#[inline(never)]
fn call_exotic_from_rust(
    cx: &mut Cx<'_>,
    function: Value,
    base: usize,
    argc: usize,
) -> Result<Value, Throw> {
    let Some(object) = function.as_object() else {
        return Err(not_a_function(cx, function));
    };
    let this = cx.heap.vm.registers[base];
    match cx.heap.object_kind(object) {
        ObjectKind::BoundFunction => {
            if !cx.heap.vm.enter_native() {
                return Err(error::stack_overflow(cx));
            }
            let internal = cx.heap.internal(object);
            let target = internal.slots[0];
            let bound_this = internal.slots[1];
            let mut args = internal.slots[2..].to_vec();
            args.extend_from_slice(&cx.heap.vm.registers[base + 1..base + 1 + argc]);
            let result = super::call(cx, target, bound_this, &args);
            cx.heap.vm.leave_native();
            result
        }
        ObjectKind::Proxy => {
            let args = cx.heap.vm.registers[base + 1..base + 1 + argc].to_vec();
            super::proxy::call(cx, object, this, &args)
        }
        // Test262's `IsHTMLDDA` returns `null`.
        _ if super::ops::is_html_dda(cx.heap, function) => Ok(Value::NULL),
        _ => Err(not_a_function(cx, function)),
    }
}

#[cold]
#[inline(never)]
fn not_a_function(cx: &mut Cx<'_>, _function: Value) -> Throw {
    error::type_error(cx, "not a function")
}

/// Constructs `function` with `argc` arguments from `registers[base + 1]`
/// (register `base` is free for the receiver) and `new_target`;
/// [`super::construct`] put them there.
pub(super) fn construct_from_rust(
    cx: &mut Cx<'_>,
    function: Value,
    base: usize,
    argc: usize,
    new_target: Value,
) -> Result<Value, Throw> {
    if cx.heap.vm.non_retaining_depth != 0 {
        return Err(error::type_error(
            cx,
            "non-retaining host function must not re-enter JavaScript",
        ));
    }
    match callee(cx.heap, function) {
        Callee::Bytecode(object, bytecode) => {
            let unit_id = cx.heap.bytecode_unit(bytecode);
            let unit = cx.unit(unit_id);
            if !unit.has(flags::CONSTRUCTOR) {
                return Err(error::not_a_constructor(cx, function));
            }
            let receiver = if unit.has(flags::DERIVED) {
                Value::UNDEFINED
            } else {
                let prototype = super::object::prototype_from_constructor(
                    cx,
                    new_target,
                    Intrinsic::ObjectPrototype,
                )?;
                alloc_receiver(cx, Value::object(prototype), u32::from(unit.this_slots))?
            };
            cx.heap.vm.registers[base] = receiver;
            let frame = Frame {
                unit: unit_id,
                function: object,
                bytecode,
                base: base as u32,
                return_pc: 0,
                return_dst: 0,
                argc: argc as u32,
                flags: frame_flags::ENTRY | frame_flags::CONSTRUCT,
            };
            if !cx.heap.vm.enter_native() {
                return Err(error::stack_overflow(cx));
            }
            let result = enter(cx, &unit, frame).and_then(|()| {
                write_new_target(cx, base, &unit, new_target);
                run(cx)
            });
            cx.heap.vm.leave_native();
            result
        }
        Callee::Native(native) if native.is_constructor() => native_from_rust(
            cx,
            native,
            CallSite {
                this: base,
                args: base + 1,
                argc,
                construct: true,
                function,
                new_target,
            },
        ),
        Callee::Native(_) => Err(error::not_a_constructor(cx, function)),
        Callee::NotCallable => construct_exotic(cx, function, base, argc, new_target),
    }
}

/// [`construct_from_rust`] for a bound function or a proxy.
#[inline(never)]
fn construct_exotic(
    cx: &mut Cx<'_>,
    function: Value,
    base: usize,
    argc: usize,
    new_target: Value,
) -> Result<Value, Throw> {
    let Some(object) = function.as_object().filter(|&object| {
        cx.heap
            .header(object)
            .has(crate::heap::object::flags::CONSTRUCTOR)
    }) else {
        return Err(error::construct_error(cx, function));
    };
    let args = cx.heap.vm.registers[base + 1..base + 1 + argc].to_vec();
    match cx.heap.object_kind(object) {
        ObjectKind::BoundFunction => {
            if !cx.heap.vm.enter_native() {
                return Err(error::stack_overflow(cx));
            }
            let internal = cx.heap.internal(object);
            let target = internal.slots[0];
            let mut all = internal.slots[2..].to_vec();
            all.extend_from_slice(&args);
            let new_target = if new_target == function {
                target
            } else {
                new_target
            };
            let result = super::construct(cx, target, &all, new_target);
            cx.heap.vm.leave_native();
            result
        }
        ObjectKind::Proxy => super::proxy::construct(cx, object, &args, new_target),
        _ => Err(error::construct_error(cx, function)),
    }
}

/// A `kind` error whose message names the key in an instruction's `imm`.
#[cold]
#[inline(never)]
fn key_error(cx: &mut Cx<'_>, kind: ErrorKind, insn: Insn, before: &str, after: &str) -> Throw {
    let mut message = error::atom_message(cx.heap, before, insn.key(), after);
    // A binding whose name was stripped (`-s`, no direct eval) is QuickJS's
    // `JS_ATOM_NULL` in `JS_ThrowReferenceErrorUninitialized`.
    if message.len() == before.len() + after.len() && after == " is not initialized" {
        message = format!("{before}lexical variable{after}")
            .encode_utf16()
            .collect();
    }
    error::throw_units(cx, kind, &message)
}

/// [`key_error`] of a script's declaration prologue: QuickJS checks the
/// declarations before the script's frame exists.
#[cold]
#[inline(never)]
fn prologue_error(
    cx: &mut Cx<'_>,
    kind: ErrorKind,
    insn: Insn,
    before: &str,
    after: &str,
) -> Throw {
    let message = error::atom_message(cx.heap, before, insn.key(), after);
    error::throw_prologue(cx, kind, &String::from_utf16_lossy(&message))
}

/// A new cell (a one-slot scope object) holding `value`, which must be
/// rooted by the caller.
#[inline(never)]
fn new_cell(cx: &mut Cx<'_>, value: Value) -> Result<Value, Throw> {
    let cell = cx
        .heap
        .alloc_scope(None, 1)
        .map_err(|error| error::heap_error(cx, error))?;
    cx.heap.scope_set(cell, 0, 0, value);
    Ok(Value::object(cell.object()))
}

/// `NewSpill`: a scope whose slots hold the locals past the window, all
/// `undefined` as a frame's locals start.
#[inline(never)]
fn new_spill(cx: &mut Cx<'_>, slots: u32) -> Result<Value, Throw> {
    let spill = cx
        .heap
        .alloc_scope(None, slots)
        .map_err(|error| error::heap_error(cx, error))?;
    for slot in 0..slots {
        cx.heap.scope_set(spill, 0, slot, Value::UNDEFINED);
    }
    Ok(Value::object(spill.object()))
}

#[cold]
#[inline(never)]
fn invalid_bytecode_operand(cx: &mut Cx<'_>, message: &str) -> Throw {
    error::type_error(cx, message)
}

#[cold]
#[inline(never)]
fn invalid_cell_operand(cx: &mut Cx<'_>) -> Throw {
    error::type_error(cx, "invalid scope cell")
}

#[cold]
#[inline(never)]
fn invalid_return_target(cx: &mut Cx<'_>) -> Throw {
    error::type_error(cx, "invalid return target")
}

#[inline(always)]
fn try_scope_slot0(objects: &Arena<ObjectHeader>, value: Value) -> Option<u32> {
    let obj = value.as_object()?;
    let header = objects.get(obj.index());
    if header.kind == ObjectKind::Scope && header.slots_log != u8::MAX {
        return Some(header.slots_start);
    }
    None
}

fn checked_scope(cx: &mut Cx<'_>, value: Value, slot: u32) -> Result<ScopeId, Throw> {
    if let Some(obj) = value.as_object() {
        let header = cx.heap.objects.get(obj.index());
        if header.kind == ObjectKind::Scope && slot < header.slots().len {
            return Ok(ScopeId(obj.index()));
        }
    }
    Err(invalid_bytecode_operand(cx, "invalid scope cell"))
}

/// Value-heap slot 0 of capture `index` of the running bytecode function.
///
/// Closure creation (`make_closure`, `closure_over_captures`, and `vm::module`)
/// allocates `FunctionRecord::scope` with at least `unit.captures.len()` slots
/// and validates every non-placeholder entry as a `Scope` cell with `>= 1` slot,
/// while `validate` guarantees `index < unit.captures.len()`.
#[inline(always)]
fn try_captured_cell_slot0(
    objects: &Arena<ObjectHeader>,
    functions: &Arena<FunctionRecord>,
    values: &ValueHeap,
    function: ObjectId,
    index: u32,
) -> Option<u32> {
    let function = objects.get(function.index());
    debug_assert_eq!(function.kind, ObjectKind::Function);
    let captures = functions.get(function.payload).scope;
    if captures == NONE {
        return None;
    }
    let captures_header = objects.get(captures);
    debug_assert!(index < captures_header.slots_len());
    let cell = values
        .get_at(captures_header.slots_start + index)
        .as_object()?;
    let cell_header = objects.get(cell.index());
    debug_assert_eq!(cell_header.kind, ObjectKind::Scope);
    debug_assert_ne!(cell_header.slots_log, u8::MAX);
    Some(cell_header.slots_start)
}

/// `MakeClosure`: a function over child `index` of the running unit, with the
/// cells its capture list names, and a `prototype` object for a constructor.
#[inline(never)]
fn make_closure(cx: &mut Cx<'_>, unit: &CodeUnit, index: u32) -> Result<Value, Throw> {
    let frame_copy = top_frame(&cx.heap.vm.frames);
    let frame = &frame_copy;
    let child = cx.heap.bytecode_child(frame.bytecode, index);
    let child_unit = cx.unit(unit.children[index as usize]);
    let mark = cx.heap.roots().mark();
    let result = (|| {
        let scope = if child_unit.captures.is_empty() {
            None
        } else {
            let count = child_unit.captures.len() as u32;
            let scope = cx
                .heap
                .alloc_scope(None, count)
                .map_err(|error| error::heap_error(cx, error))?;
            for (slot, capture) in child_unit.captures.iter().enumerate() {
                let value = match *capture {
                    Capture::None => Value::UNDEFINED,
                    Capture::Register(register) => {
                        let val = cx.heap.vm.registers[frame.base as usize + register as usize];
                        checked_scope(cx, val, 0)?;
                        val
                    }
                    Capture::Slot(slot) => {
                        let spill_val = cx.heap.vm.registers
                            [frame.base as usize + unit.spill_register as usize];
                        let spill = checked_scope(cx, spill_val, u32::from(slot))?;
                        let val = cx.heap.scope_get(spill, 0, u32::from(slot));
                        checked_scope(cx, val, 0)?;
                        val
                    }
                    Capture::Outer(outer) => {
                        let Some(captures) = cx.heap.function_scope(frame.function) else {
                            return Err(invalid_bytecode_operand(cx, "missing closure scope"));
                        };
                        let captures =
                            checked_scope(cx, Value::object(captures.object()), u32::from(outer))?;
                        let val = cx.heap.scope_get(captures, 0, u32::from(outer));
                        if !val.is_undefined() && !val.is_empty() {
                            checked_scope(cx, val, 0)?;
                        }
                        val
                    }
                };
                cx.heap.scope_set(scope, 0, slot as u32, value);
            }
            cx.heap.roots().push(Value::object(scope.object()));
            Some(scope)
        };
        closure_function(cx, child, &child_unit, scope).map(Value::object)
    })();
    cx.heap.roots().truncate(mark);
    result
}

/// The `[[Prototype]]` of a closure of `unit` and the index of its kind in
/// the closure shape caches.
fn closure_kind(unit: &CodeUnit) -> (Intrinsic, usize) {
    match (unit.has(flags::GENERATOR), unit.has(flags::ASYNC)) {
        (false, false) if unit.has(flags::PROTOTYPE) => (Intrinsic::FunctionPrototype, 1),
        (false, false) => (Intrinsic::FunctionPrototype, 0),
        (false, true) => (Intrinsic::AsyncFunctionPrototype, 2),
        (true, false) => (Intrinsic::GeneratorFunctionPrototype, 3),
        (true, true) => (Intrinsic::AsyncGeneratorFunctionPrototype, 4),
    }
}

/// The function object of a closure over `scope` for bytecode record
/// `child` of unit `child_unit`; rooted. Its `length`, `name` and
/// `prototype` are pending: the shape has their keys and attributes, the
/// values come with [`materialize_closure`] when an own-property operation
/// first needs one.
fn closure_function(
    cx: &mut Cx<'_>,
    child: BytecodeId,
    child_unit: &CodeUnit,
    scope: Option<ScopeId>,
) -> Result<ObjectId, Throw> {
    let (prototype, cache) = closure_kind(child_unit);
    let function_prototype = if prototype.lazy_group().is_some() {
        let mark = cx.heap.roots().mark();
        if let Some(scope) = scope {
            cx.heap.roots().push(Value::object(ObjectId(scope.0)));
        }
        let res = cx.ensure_intrinsic_throw(prototype);
        cx.heap.roots().truncate(mark);
        res?
    } else {
        cx.realm.intrinsic(prototype)
    };
    let function = cx
        .heap
        .alloc_closure(Some(function_prototype), scope, child)
        .map_err(|error| error::heap_error(cx, error))?;
    cx.heap.roots().push(Value::object(function));
    if child_unit.has(flags::CONSTRUCTOR) {
        cx.heap
            .set_object_flag(function, crate::heap::object::flags::CONSTRUCTOR);
    }
    match cx.heap.pending_closure_shapes[cache] {
        Some(shape) if cx.heap.prototype_of_shape(shape) == Some(function_prototype) => {
            cx.heap.apply_pending_shape(function, shape);
        }
        _ => {
            let names = cx.realm.names;
            let data = PropertyFlags::data(false, false, true);
            let mut entries = vec![
                (Names::key(names.length), data),
                (Names::key(names.name), data),
            ];
            if child_unit.has(flags::PROTOTYPE) {
                entries.push((
                    Names::key(names.prototype),
                    PropertyFlags::data(true, false, false),
                ));
            }
            let shape = cx
                .heap
                .pending_closure_shape(function, &entries)
                .map_err(|error| error::heap_error(cx, error))?;
            cx.heap.pending_closure_shapes[cache] = Some(shape);
        }
    }
    Ok(function)
}

/// Gives a pending closure the values of its `length`, `name` and
/// `prototype` (a new object, unless `prototype` supplies the value a write
/// stores) and the closure shape of its kind. No JavaScript runs, so the
/// laziness is unobservable.
#[cold]
#[inline(never)]
pub(crate) fn materialize_closure(
    cx: &mut Cx<'_>,
    function: ObjectId,
    prototype: Option<Value>,
) -> Result<(), Throw> {
    let bytecode = cx
        .heap
        .function_bytecode(function)
        .expect("a bytecode closure");
    let unit = cx.unit(cx.heap.bytecode_unit(bytecode));
    let mark = cx.heap.roots().mark();
    cx.heap.roots().push(Value::object(function));
    if let Some(prototype) = prototype {
        cx.heap.roots().push(prototype);
    }
    let result = closure_properties(cx, function, &unit, prototype);
    cx.heap.roots().truncate(mark);
    result
}

fn closure_properties(
    cx: &mut Cx<'_>,
    function: ObjectId,
    unit: &CodeUnit,
    prototype: Option<Value>,
) -> Result<(), Throw> {
    let generator = unit.has(flags::GENERATOR);
    let asynchronous = unit.has(flags::ASYNC);
    let (_, cache) = closure_kind(unit);
    let names = cx.realm.names;
    let name = Value::string(unit.name_atom.unwrap_or(names.empty));
    let length = Value::int32(i32::from(unit.length));
    // The `prototype` object, created before the slots so the function stays
    // pending, a consistent state, at the safepoint.
    let instance = match prototype {
        _ if !unit.has(flags::PROTOTYPE) => None,
        Some(prototype) => Some(prototype),
        None => {
            let object_prototype = cx.ensure_intrinsic_throw(match (generator, asynchronous) {
                (true, false) => Intrinsic::GeneratorPrototype,
                (true, true) => Intrinsic::AsyncGeneratorPrototype,
                _ => Intrinsic::ObjectPrototype,
            })?;
            let heap = &mut *cx.heap;
            let instance = heap
                .alloc_object(ObjectKind::Ordinary, Some(object_prototype), 1)
                .and_then(|instance| {
                    if !generator {
                        heap.add_property(
                            instance,
                            Names::key(names.constructor),
                            PropertyFlags::data(true, false, true),
                            Value::object(function),
                        )?;
                    }
                    Ok(instance)
                })
                .map_err(|error| error::heap_error(cx, error))?;
            // Rooted like the function: the slots and the shape's slow path
            // allocate.
            cx.heap.roots().push(Value::object(instance));
            Some(Value::object(instance))
        }
    };
    let values = [length, name, instance.unwrap_or(Value::UNDEFINED)];
    let count = if instance.is_some() { 3 } else { 2 };
    cx.heap
        .unpend_closure(function, count)
        .map_err(|error| error::heap_error(cx, error))?;
    let function_prototype = cx.heap.prototype_of(function);
    match cx.heap.closure_shapes[cache] {
        Some(shape) if cx.heap.prototype_of_shape(shape) == function_prototype => {
            cx.heap
                .apply_closure_shape(function, shape, &values[..count as usize]);
        }
        _ => {
            let heap = &mut *cx.heap;
            let mut result = crate::builtins::define_name_length(
                heap,
                &names,
                function,
                name,
                unit.length.into(),
            );
            if let (Ok(()), Some(instance)) = (result, instance) {
                result = heap.add_property(
                    function,
                    Names::key(names.prototype),
                    PropertyFlags::data(true, false, false),
                    instance,
                );
            }
            result.map_err(|error| error::heap_error(cx, error))?;
            if !cx.heap.is_dictionary(function) {
                cx.heap.closure_shapes[cache] = Some(cx.heap.shape_of(function));
            }
        }
    }
    Ok(())
}

/// A closure for child `index` of `root`'s unit whose captures are all of
/// `root`'s own (a module's hoisted function declarations, created while
/// linking).
pub(crate) fn closure_over_captures(
    cx: &mut Cx<'_>,
    root: ObjectId,
    index: u32,
) -> Result<ObjectId, Throw> {
    let bytecode = cx
        .heap
        .function_bytecode(root)
        .expect("a bytecode function");
    let unit = cx.unit(cx.heap.bytecode_unit(bytecode));
    let child = cx.heap.bytecode_child(bytecode, index);
    let child_unit = cx.unit(unit.children[index as usize]);
    let mark = cx.heap.roots().mark();
    let result = (|| {
        let scope = if child_unit.captures.is_empty() {
            None
        } else {
            let count = child_unit.captures.len() as u32;
            let scope = cx
                .heap
                .alloc_scope(None, count)
                .map_err(|error| error::heap_error(cx, error))?;
            let captures = cx.heap.function_scope(root);
            for (slot, capture) in child_unit.captures.iter().enumerate() {
                let value = match (*capture, captures) {
                    (Capture::Outer(outer), Some(captures)) => {
                        let captures =
                            checked_scope(cx, Value::object(captures.object()), u32::from(outer))?;
                        let val = cx.heap.scope_get(captures, 0, u32::from(outer));
                        if !val.is_undefined() && !val.is_empty() {
                            checked_scope(cx, val, 0)?;
                        }
                        val
                    }
                    (Capture::None, _) => Value::UNDEFINED,
                    _ => {
                        return Err(error::throw(
                            cx,
                            ErrorKind::Internal,
                            "a hoisted function captures a local",
                        ));
                    }
                };
                cx.heap.scope_set(scope, 0, slot as u32, value);
            }
            cx.heap.roots().push(Value::object(scope.object()));
            Some(scope)
        };
        closure_function(cx, child, &child_unit, scope)
    })();
    cx.heap.roots().truncate(mark);
    result
}

/// `New`'s receiver: an ordinary object inheriting from the constructor's
/// `prototype`, sized by the site's learned slot count. A hit is a shape
/// compare on the constructor and a load of its `prototype` slot, read live; a
/// miss looks it up and refills the entry with the constructor's static
/// `this.x =` count.
#[inline]
fn construct_receiver(
    cx: &mut Cx<'_>,
    constructor: ObjectId,
    new_target: Value,
    this_slots: u16,
    site: Option<usize>,
) -> Result<Value, Throw> {
    let Some(site) = site else {
        if new_target != Value::object(constructor) {
            let prototype = super::object::prototype_from_constructor(
                cx,
                new_target,
                Intrinsic::ObjectPrototype,
            )?;
            return alloc_receiver(cx, Value::object(prototype), u32::from(this_slots));
        }
        let names = cx.realm.names;
        let prototype = property::get_value(cx, constructor, Names::key(names.prototype))?;
        return alloc_receiver(cx, prototype, u32::from(this_slots));
    };
    let entry = cx.heap.ics.entries[site];
    let heap = &*cx.heap;
    let shape = heap.shape_of(constructor).index();
    let (prototype, slots) = if shape == entry.w0 {
        let prototype = heap.get_slot(constructor, entry.w1);
        cx.heap.ics.count_hit(IcKind::Construct);
        (prototype, entry.w2)
    } else {
        let names = cx.realm.names;
        let key = Names::key(names.prototype);
        let slots = u32::from(this_slots);
        // A pending constructor's first `new` materializes it, so the entry
        // fills with the shape it keeps.
        super::object::materialize_for(cx, constructor, key)?;
        let heap = &*cx.heap;
        let shape = heap.shape_of(constructor).index();
        match heap.lookup_own(constructor, key) {
            Some((slot, property))
                if !property.has(PropertyFlags::ACCESSOR) && !heap.is_dictionary(constructor) =>
            {
                let prototype = heap.get_slot(constructor, slot);
                let fill = IcEntry {
                    w0: shape,
                    w1: slot,
                    w2: slots,
                    w3: NONE,
                };
                let filled = cx.heap.ics.record(site, fill);
                cx.heap.ics.count_miss(site, filled);
                (prototype, slots)
            }
            _ => {
                cx.heap.ics.count_miss(site, false);
                (property::get_value(cx, constructor, key)?, slots)
            }
        }
    };
    alloc_receiver(cx, prototype, slots)
}

/// An ordinary object inheriting from `prototype` (`%Object.prototype%`
/// when it is not an object) with room for `slots` properties.
fn alloc_receiver(cx: &mut Cx<'_>, prototype: Value, slots: u32) -> Result<Value, Throw> {
    let prototype = prototype
        .as_object()
        .unwrap_or_else(|| cx.realm.intrinsic(Intrinsic::ObjectPrototype));
    cx.heap
        .alloc_object(
            ObjectKind::Ordinary,
            Some(prototype),
            slots.max(MIN_OPEN_SLOTS),
        )
        .map(Value::object)
        .map_err(|error| error::heap_error(cx, error))
}

/// The slots a constructed receiver or an empty literal reserves at least: such
/// objects usually gain properties after creation (a tree node's children), and
/// a transition into a free slot is a cache hit where a full range is a miss
/// and a copy (measured on Splay).
const MIN_OPEN_SLOTS: u32 = 4;

/// The most receiver slots a construct entry learns: an object past the
/// dictionary threshold leaves the transition tree anyway.
const MAX_LEARNED_SLOTS: u32 = 2 * crate::shape::DICTIONARY_THRESHOLD;

/// Constructor-size learning: when a constructor's frame returns to the `New`
/// that entered it, the site's entry keeps the larger of its slot count and the
/// slots the receiver grew to, so the next construction reserves what chained
/// constructors added.
#[inline(never)]
fn learn_receiver_size(cx: &mut Cx<'_>, done: &Frame) {
    if done.flags & frame_flags::ENTRY != 0 {
        return;
    }
    // A receiver that fits the slots every receiver gets teaches nothing:
    // checked first, so a constructor that stays small pays only this.
    let Some(receiver) = cx.heap.vm.registers[done.base as usize].as_object() else {
        return;
    };
    let width = cx.heap.shape(cx.heap.shape_of(receiver)).width;
    if width <= MIN_OPEN_SLOTS {
        return;
    }
    let caller = cx.heap.vm.frames.last().expect("a caller");
    let unit = cx.unit(caller.unit);
    let insn = unit.code[done.return_pc as usize - 1];
    if insn.op != Opcode::New && insn.op != Opcode::NewPerceus {
        return;
    }
    let site = unit.ic_base as usize + insn.imm as usize;
    let mut entry = cx.heap.ics.entries[site];
    if !entry.is_filled() || cx.heap.is_dictionary(receiver) {
        return;
    }
    if width > entry.w2 {
        entry.w2 = width.min(MAX_LEARNED_SLOTS);
        cx.heap.ics.entries[site] = entry;
    }
}

/// `GetGlobal` and `GetGlobalOrUndefined` past the cache: a binding of the
/// global lexical environment first, then an own data property of the global
/// object; both fill the entry with the global generation and the holder. A
/// lexical binding in the TDZ throws and is not cached; anything else (an
/// accessor, a global found on `%Object.prototype%`) is read uncached.
#[inline(never)]
fn get_global(cx: &mut Cx<'_>, insn: Insn, site: usize) -> Result<Value, Throw> {
    let key = insn.key();
    let global = cx.realm.global();
    let lexical = cx.realm.intrinsic(Intrinsic::GlobalLexical);
    for holder in [lexical, global] {
        if let Some((slot, property)) = cx.heap.lookup_own(holder, key) {
            if holder == global && property.has(PropertyFlags::AUTOINIT) {
                crate::builtins::materialize_global(cx, key)
                    .map_err(|error| error::heap_error(cx, error))?;
                if let Some((slot, property)) = cx.heap.lookup_own(global, key)
                    && !property.has(PropertyFlags::ACCESSOR | PropertyFlags::AUTOINIT)
                {
                    let value = cx.heap.get_slot(global, slot);
                    let entry = global_entry(cx.heap, global, slot, property);
                    let filled =
                        insn.site() != Some(GLOBAL_NO_SITE) && cx.heap.ics.record(site, entry);
                    cx.heap.ics.count_miss(site, filled);
                    return Ok(value);
                }
                break;
            }
            if !property.has(PropertyFlags::ACCESSOR) {
                let value = cx.heap.get_slot(holder, slot);
                if value.is_empty() {
                    cx.heap.ics.count_miss(site, false);
                    return Err(key_error(
                        cx,
                        ErrorKind::Reference,
                        insn,
                        "",
                        " is not initialized",
                    ));
                }
                let entry = global_entry(cx.heap, holder, slot, property);
                let filled = insn.site() != Some(GLOBAL_NO_SITE) && cx.heap.ics.record(site, entry);
                cx.heap.ics.count_miss(site, filled);
                return Ok(value);
            }
        }
    }
    cx.heap.ics.count_miss(site, false);
    match property::lookup(cx.heap, &cx.realm.names, global, key) {
        property::Lookup::Hit(found) => property::value_of(cx, Some(found), Value::object(global)),
        property::Lookup::Exotic(holder) => {
            if super::object::has_property(cx, holder, key)? {
                super::object::get(cx, holder, key, Value::object(global))
            } else if insn.op == Opcode::GetGlobalOrUndefined {
                Ok(Value::UNDEFINED)
            } else {
                Err(key_error(
                    cx,
                    ErrorKind::Reference,
                    insn,
                    "'",
                    "' is not defined",
                ))
            }
        }
        property::Lookup::Miss if insn.op == Opcode::GetGlobalOrUndefined => Ok(Value::UNDEFINED),
        property::Lookup::Miss => Err(key_error(
            cx,
            ErrorKind::Reference,
            insn,
            "'",
            "' is not defined",
        )),
    }
}

/// `SetGlobal` past the cache: a lexical binding first (its TDZ and
/// `const` checked), else the uncached write to the global object; then a
/// fill when the binding is writable data.
#[inline(never)]
fn set_global(
    cx: &mut Cx<'_>,
    insn: Insn,
    value: Value,
    strict: bool,
    site: usize,
) -> Result<(), Throw> {
    let key = insn.key();
    let global = cx.realm.global();
    let lexical = cx.realm.intrinsic(Intrinsic::GlobalLexical);
    if let Some((slot, property)) = cx.heap.lookup_own(lexical, key) {
        if cx.heap.get_slot(lexical, slot).is_empty() {
            cx.heap.ics.count_miss(site, false);
            return Err(key_error(
                cx,
                ErrorKind::Reference,
                insn,
                "",
                " is not initialized",
            ));
        }
        if !property.has(PropertyFlags::WRITABLE) {
            cx.heap.ics.count_miss(site, false);
            return Err(key_error(cx, ErrorKind::Type, insn, "'", "' is read-only"));
        }
        cx.heap.set_slot(lexical, slot, value);
        let entry = global_entry(cx.heap, lexical, slot, property);
        let filled = insn.site() != Some(GLOBAL_NO_SITE) && cx.heap.ics.record(site, entry);
        cx.heap.ics.count_miss(site, filled);
        return Ok(());
    }
    if strict && !property::has(cx, global, key)? {
        return Err(key_error(
            cx,
            ErrorKind::Reference,
            insn,
            "'",
            "' is not defined",
        ));
    }
    property::set_on(cx, global, key, value, strict)?;
    let heap = &mut *cx.heap;
    let filled = match heap.lookup_own(global, key) {
        Some((slot, property))
            if insn.site() != Some(GLOBAL_NO_SITE)
                && property.has(PropertyFlags::WRITABLE)
                && !property.has(PropertyFlags::ACCESSOR) =>
        {
            let entry = global_entry(heap, global, slot, property);
            heap.ics.record(site, entry)
        }
        _ => false,
    };
    heap.ics.count_miss(site, filled);
    Ok(())
}

/// A global entry: the generation, the slot, the flags and the holder (the
/// global object or the lexical environment).
fn global_entry(heap: &Heap, holder: ObjectId, slot: u32, property: PropertyFlags) -> IcEntry {
    IcEntry {
        w0: heap.global_generation,
        w1: slot,
        w2: u32::from(property.bits()),
        w3: holder.index(),
    }
}

/// Initializes a script-level binding (`PutVarInit`): a lexical binding
/// leaving its TDZ, or a `var` or function on the global object.
#[inline(never)]
fn define_global(
    cx: &mut Cx<'_>,
    key: PropertyKey,
    value: Value,
    overwrite: bool,
    configurable: bool,
) -> Result<(), Throw> {
    let lexical = cx.realm.intrinsic(Intrinsic::GlobalLexical);
    // Only an initialization writes a lexical binding of the name; a `var`
    // that an Annex B or labelled function declared beside it stays the
    // global object's (QuickJS's closure variables of each kind).
    if overwrite && let Some((slot, _)) = cx.heap.lookup_own(lexical, key) {
        cx.heap.set_slot(lexical, slot, value);
        return Ok(());
    }
    let global = cx.realm.global();
    let heap = &mut *cx.heap;
    if let Some((slot, property)) = heap.lookup_own(global, key) {
        if overwrite {
            if property.has(PropertyFlags::ACCESSOR) || property.has(PropertyFlags::CONFIGURABLE) {
                // `CreateGlobalFunctionBinding` over a configurable property.
                let descriptor = super::object::Descriptor::data(value, true, true, configurable);
                super::object::define_property_or_throw(cx, global, key, &descriptor)?;
            } else {
                heap.set_slot(global, slot, value);
            }
        }
        return Ok(());
    }
    if !heap
        .header(global)
        .has(crate::heap::object::flags::EXTENSIBLE)
    {
        let message = format!(
            "cannot define variable '{}'",
            property::atom_text(heap, key)
        );
        return Err(error::type_error(cx, &message));
    }
    heap.add_property(
        global,
        key,
        PropertyFlags::data(true, true, configurable),
        value,
    )
    .map_err(|error| error::heap_error(cx, error))
}

/// `delete name` of a global: a lexical binding is not deletable.
#[inline(never)]
fn delete_global(cx: &mut Cx<'_>, key: PropertyKey) -> Result<Value, Throw> {
    let lexical = cx.realm.intrinsic(Intrinsic::GlobalLexical);
    if cx.heap.lookup_own(lexical, key).is_some() {
        return Ok(Value::FALSE);
    }
    let global = Value::object(cx.realm.global());
    property::delete(cx, global, key, false).map(Value::bool)
}

/// The declaration forms and checks of a script's prologue.
#[inline(never)]
fn declare_global(cx: &mut Cx<'_>, insn: Insn) -> Result<(), Throw> {
    let key = insn.key();
    let lexical = cx.realm.intrinsic(Intrinsic::GlobalLexical);
    let global = cx.realm.global();
    match insn.op {
        Opcode::DeclareGlobal => {
            let configurable = insn.b & global_flags::EVAL != 0;
            define_global(cx, key, Value::UNDEFINED, false, configurable)
        }
        Opcode::DeclareGlobalLet | Opcode::DeclareGlobalConst => {
            // A name an Annex B function masked may be declared twice: the
            // first declaration's binding and kind stay, as in QuickJS.
            if cx.heap.lookup_own(lexical, key).is_some() {
                return Ok(());
            }
            let writable = insn.op == Opcode::DeclareGlobalLet;
            cx.heap
                .add_property(
                    lexical,
                    key,
                    PropertyFlags::data(writable, true, false),
                    Value::EMPTY,
                )
                .map_err(|error| error::heap_error(cx, error))
        }
        Opcode::CheckGlobalVar if insn.b & global_flags::LEXICAL_CONFLICT != 0 => {
            if cx.heap.lookup_own(lexical, key).is_some() {
                return Err(prologue_error(
                    cx,
                    ErrorKind::Syntax,
                    insn,
                    "redeclaration of '",
                    "'",
                ));
            }
            Ok(())
        }
        Opcode::CheckGlobalVar => {
            // CanDeclareGlobalFunction / CanDeclareGlobalVar (9.1.1.4.16-17).
            let declarable = match cx.heap.lookup_own(global, key) {
                None => cx
                    .heap
                    .header(global)
                    .has(crate::heap::object::flags::EXTENSIBLE),
                Some(_) if insn.b & global_flags::FUNCTION == 0 => true,
                Some((_, property)) => {
                    property.has(PropertyFlags::CONFIGURABLE)
                        || (!property.has(PropertyFlags::ACCESSOR)
                            && property.has(PropertyFlags::WRITABLE)
                            && property.has(PropertyFlags::ENUMERABLE))
                }
            };
            if !declarable {
                return Err(prologue_error(
                    cx,
                    ErrorKind::Type,
                    insn,
                    "cannot define variable '",
                    "'",
                ));
            }
            Ok(())
        }
        _ => {
            let restricted = cx.heap.lookup_own(lexical, key).is_some()
                || cx
                    .heap
                    .lookup_own(global, key)
                    .is_some_and(|(_, property)| !property.has(PropertyFlags::CONFIGURABLE));
            if restricted {
                return Err(prologue_error(
                    cx,
                    ErrorKind::Syntax,
                    insn,
                    "redeclaration of '",
                    "'",
                ));
            }
            Ok(())
        }
    }
}

/// The cache site of a global form, in `b | c << 8`.
#[inline(always)]
fn global_site(insn: Insn) -> usize {
    insn.b as usize | (insn.c as usize) << 8
}

/// The running frame's registers. The register file keeps [`SPAN`] values
/// reserved past `top`, so the window can be taken at any frame's base.
type Window = [Value; SPAN];

#[cfg_attr(not(debug_assertions), inline(always))]
fn window(registers: &mut [Value], base: usize) -> &mut Window {
    (&mut registers[base..base + SPAN])
        .try_into()
        .expect("a reserved window")
}

/// Runs the top frame from its start until the entry frame returns.
fn run(cx: &mut Cx<'_>) -> Result<Value, Throw> {
    run_at(cx, 0)
}

/// Unit `id` for the loop, when it or the unit the loop leaves is dynamic:
/// `held` keeps a dynamic one alive while it runs and lets go of the last.
#[cold]
#[inline(never)]
fn switch_unit<'h>(
    code: &'h CodeStore,
    heap: &Heap,
    held: &'h mut Option<Rc<CodeUnit>>,
    id: CodeUnitId,
) -> &'h CodeUnit {
    if !id.is_dynamic() {
        *held = None;
        return code.get(id);
    }
    held.insert(heap.code.get(id))
}

/// Transfer an already resolved dynamic callee without looking it up again.
/// Keep reference-count cleanup off the static call's entry path.
#[cold]
#[inline(never)]
fn hold_dynamic_unit(held: &mut Option<Rc<CodeUnit>>, next: Rc<CodeUnit>) -> &CodeUnit {
    held.insert(next)
}

#[cold]
#[inline(never)]
fn clear_dynamic_unit(held: &mut Option<Rc<CodeUnit>>) {
    *held = None;
}

/// Starts a resumed entry frame by throwing `thrown` at the instruction before
/// `pc`: its handler takes it, or the frame is popped and the throw returned.
pub(super) fn run_throwing(cx: &mut Cx<'_>, pc: usize, thrown: Value) -> Result<Value, Throw> {
    if cx.heap.has_unique() {
        cx.heap.saturate_value_rc(thrown);
    }
    let frame = *cx.heap.vm.frames.last().expect("an entry frame");
    let unit = cx.unit(frame.unit);
    let at = pc.saturating_sub(1);
    if let Some(handler) = unit
        .handlers
        .iter()
        .find(|handler| handler.start as usize <= at && at < handler.end as usize)
        .filter(|_| error::catchable(cx))
    {
        cx.heap.vm.registers[frame.base as usize + handler.register as usize] = thrown;
        return run_at(cx, handler.target as usize);
    }
    cx.heap.vm.pop_frame();
    Err(Throw(thrown))
}

/// Completion of a call from the loop. A successful bytecode entry updates
/// the caller's local Frame in place and carries only the resolved code owner.
enum Called<'a> {
    Entered(UnitRef<'a>),
    Value(Value),
    Threw(Throw),
    Exit(Value),
    Resume(Resume),
}

/// The uncommon entry logic. Ordinary static bytecode calls enter directly;
/// construction and tail-call kinds remain compile-time constants here.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn invoke<'a, const CONSTRUCT: bool, const TAIL: bool>(
    cx: &mut Cx<'a>,
    frame: &mut Frame,
    caller: &CodeUnit,
    mut function: Value,
    mut target: Callee,
    mut window: usize,
    mut this: Value,
    mut argc: usize,
    pc: usize,
    dst: u8,
    site: Option<usize>,
) -> Called<'a> {
    let base = frame.base as usize;
    let mut via = 0;
    if let Callee::Native(Native::FunctionCall | Native::FunctionApply) = target
        && !CONSTRUCT
    {
        match rewrite_call(cx, base, window, function, this, argc) {
            Ok(rewritten) => (target, function, window, this, argc, via) = rewritten,
            Err(throw) => return Called::Threw(throw),
        }
    }
    match target {
        Callee::Bytecode(object, bytecode) => {
            let unit_id = cx.heap.bytecode_unit(bytecode);
            let mut flags = via;
            if CONSTRUCT {
                flags |= frame_flags::CONSTRUCT;
            }
            if TAIL {
                flags |= frame_flags::TAIL;
            }
            let next_frame = Frame {
                unit: unit_id,
                function: object,
                bytecode,
                base: (base + window) as u32,
                return_pc: pc as u32,
                return_dst: (base + dst as usize) as u32,
                argc: argc as u32,
                flags,
            };
            let next = cx.unit(unit_id);
            match enter_callee::<CONSTRUCT, TAIL>(cx, &next, &next_frame, function, this, site) {
                Entry::Entered => {
                    *frame = next_frame;
                    Called::Entered(next)
                }
                Entry::Threw(throw) | Entry::Failed(Err(throw)) => Called::Threw(throw),
                Entry::Failed(Ok(value)) => Called::Value(value),
            }
        }
        other => {
            let result = call_other(
                cx,
                other,
                function,
                base + window,
                this,
                argc,
                CONSTRUCT,
                pc - 1,
            );
            complete_call(cx, frame_end(frame, caller), result, TAIL)
        }
    }
}

/// Native/exotic completion is shared out of line; bytecode entries never
/// need this restoration or the tail-call return rules.
#[inline(never)]
fn complete_call<'a>(
    cx: &mut Cx<'_>,
    end: u32,
    result: Result<Value, Throw>,
    tail: bool,
) -> Called<'a> {
    cx.heap.vm.top = end;
    match result {
        Ok(value) if tail => match finish_return(cx, value) {
            Returned::Exit(value) => Called::Exit(value),
            Returned::Resume(pc) => Called::Resume(pc),
        },
        Ok(value) => Called::Value(value),
        Err(throw) => Called::Threw(throw),
    }
}

/// Tail calls, construction and spread stay out of the ordinary call's loop
/// arm. A spread expands before resolving the callee, preserving error order.
#[inline(never)]
fn special_call<'a>(
    cx: &mut Cx<'a>,
    frame: &mut Frame,
    unit: &CodeUnit,
    insn: Insn,
    pc: usize,
) -> Called<'a> {
    let base = frame.base as usize;
    let b = insn.b as usize;
    match insn.op {
        Opcode::New | Opcode::NewSpread => {
            let function = cx.heap.vm.registers[base + b];
            let (argc, site) = if insn.op == Opcode::NewSpread {
                let argc = match arguments::spread(cx, base + b + 1) {
                    Ok(count) => count,
                    Err(throw) => return Called::Threw(throw),
                };
                (argc, None)
            } else {
                (
                    insn.c as usize,
                    Some(unit.ic_base as usize + insn.imm as usize),
                )
            };
            invoke::<true, false>(
                cx,
                frame,
                unit,
                function,
                callee(cx.heap, function),
                b + 1,
                Value::UNDEFINED,
                argc,
                pc,
                insn.a,
                site,
            )
        }
        Opcode::CallSpread => {
            let function = cx.heap.vm.registers[base + b];
            let this = cx.heap.vm.registers[base + b + 1];
            let argc = match arguments::spread(cx, base + b + 1) {
                Ok(count) => count,
                Err(throw) => return Called::Threw(throw),
            };
            invoke::<false, false>(
                cx,
                frame,
                unit,
                function,
                callee(cx.heap, function),
                b + 1,
                this,
                argc,
                pc,
                insn.a,
                None,
            )
        }
        Opcode::CallPerceus => {
            let method = (insn.imm & perceus_call::METHOD) != 0;
            let at = b + usize::from(method);
            let this = if method {
                cx.heap.vm.registers[base + b]
            } else {
                Value::UNDEFINED
            };
            let function = cx.heap.vm.registers[base + at];
            let target = callee(cx.heap, function);
            let argc = insn.c as usize;
            let borrow_mask = (insn.imm & perceus_call::BORROW_MASK) as u8;
            let drop_mask =
                ((insn.imm & perceus_call::DROP_MASK) >> perceus_call::DROP_SHIFT) as u8;
            let borrow_only = (insn.imm & perceus_call::BORROW_ONLY) != 0;
            if let Callee::Bytecode(object, bytecode) = target {
                let id = cx.heap.bytecode_unit(bytecode);
                if !id.is_dynamic() {
                    if insn.imm == 0
                        && argc >= 1
                        && (!unit.has(flags::PERCEUS_UNIQUE)
                            || frame.flags & frame_flags::PERCEUS_CALL != 0)
                    {
                        let (next, plan) = cx.static_code.call_entry(id);
                        if next.has(flags::PERCEUS_UNIQUE)
                            && (next.perceus_flags & crate::bytecode::perceus_flags::TREE_PARAM0)
                                == 0
                            && matches!(plan, crate::bytecode::call_plan::CallPlan::None)
                            && !cx
                                .heap
                                .is_unique_parent_value(cx.heap.vm.registers[base + at + 1])
                        {
                            let next_base = base + at;
                            match prepare_frame(cx, next, next_base, argc, this, object) {
                                Ok(end) => {
                                    let next_frame = Frame {
                                        unit: id,
                                        function: object,
                                        bytecode,
                                        base: next_base as u32,
                                        return_pc: pc as u32,
                                        return_dst: (base + insn.a as usize) as u32,
                                        argc: argc as u32,
                                        flags: frame_flags::PERCEUS_CALL,
                                    };
                                    cx.heap.vm.push_frame(next_frame);
                                    cx.heap.vm.top = end;
                                    *frame = next_frame;
                                    return Called::Entered(UnitRef::Static(next));
                                }
                                Err(throw) => {
                                    let leftover = cx.heap.vm.registers[next_base + 1];
                                    cx.heap.vm.registers[next_base + 1] = Value::UNDEFINED;
                                    cx.heap.drop_perceus_value(leftover);
                                    for k in 0..argc {
                                        cx.heap.vm.registers[next_base + 1 + k] = Value::UNDEFINED;
                                    }
                                    return match entry_failed(cx, next, throw, false) {
                                        Ok(value) => Called::Value(value),
                                        Err(throw) => Called::Threw(throw),
                                    };
                                }
                            }
                        }
                    } else if borrow_only {
                        let (next, plan) = cx.static_code.call_entry(id);
                        let next_base = base + at;
                        let mut any_unique_borrow = false;
                        if cx.heap.has_unique() && borrow_mask != 0 {
                            let unsatisfied = borrow_mask & !next.borrow_args;
                            let callee_tree = (next.perceus_flags
                                & crate::bytecode::perceus_flags::TREE_BORROW)
                                != 0;
                            for k in 0..argc.min(8) {
                                if (borrow_mask & (1 << k)) != 0 {
                                    let arg = cx.heap.vm.registers[next_base + 1 + k];
                                    if ((unsatisfied | drop_mask) & (1 << k)) != 0
                                        || (!callee_tree && cx.heap.is_unique_parent_value(arg))
                                    {
                                        cx.heap.saturate_value_rc(arg);
                                    } else if cx.heap.is_unique_value(arg) {
                                        any_unique_borrow = true;
                                    }
                                }
                            }
                        }
                        if !matches!(plan, crate::bytecode::call_plan::CallPlan::None) {
                            let value =
                                call_plan::value(cx, next, plan, next_base, argc, this, object);
                            if !value.is_empty() {
                                if any_unique_borrow {
                                    for k in 0..argc {
                                        cx.heap.vm.registers[next_base + 1 + k] = Value::UNDEFINED;
                                    }
                                }
                                return Called::Value(value);
                            }
                        }
                        let fflags = if any_unique_borrow {
                            frame_flags::PERCEUS_BORROW
                        } else {
                            0
                        };
                        return match prepare_frame(cx, next, next_base, argc, this, object) {
                            Ok(end) => {
                                let next_frame = Frame {
                                    unit: id,
                                    function: object,
                                    bytecode,
                                    base: next_base as u32,
                                    return_pc: pc as u32,
                                    return_dst: (base + insn.a as usize) as u32,
                                    argc: argc as u32,
                                    flags: fflags,
                                };
                                cx.heap.vm.push_frame(next_frame);
                                cx.heap.vm.top = end;
                                *frame = next_frame;
                                Called::Entered(UnitRef::Static(next))
                            }
                            Err(throw) => {
                                if any_unique_borrow {
                                    for k in 0..argc {
                                        cx.heap.vm.registers[next_base + 1 + k] = Value::UNDEFINED;
                                    }
                                }
                                match entry_failed(cx, next, throw, false) {
                                    Ok(value) => Called::Value(value),
                                    Err(throw) => Called::Threw(throw),
                                }
                            }
                        };
                    }
                }
            }
            let tree_return = (insn.imm & perceus_call::TREE_RETURN) != 0;
            let linear_arg0 = !borrow_only && argc >= 1 && (borrow_mask & 1) == 0;
            let (perceus_unique, callee_borrow, callee_pflags) = match target {
                Callee::Bytecode(_, bytecode) => {
                    let u = cx.unit(cx.heap.bytecode_unit(bytecode));
                    (u.has(flags::PERCEUS_UNIQUE), u.borrow_args, u.perceus_flags)
                }
                Callee::Native(Native::StringConcat) => {
                    (false, u8::MAX, crate::bytecode::perceus_flags::TREE_BORROW)
                }
                Callee::Native(Native::HostFunction)
                    if native::is_non_retaining_host_fn(cx.heap, function) =>
                {
                    (false, u8::MAX, crate::bytecode::perceus_flags::TREE_BORROW)
                }
                _ => (false, 0u8, 0u8),
            };
            let callee_tree_param0 =
                (callee_pflags & crate::bytecode::perceus_flags::TREE_PARAM0) != 0;
            let callee_tree_borrow =
                (callee_pflags & crate::bytecode::perceus_flags::TREE_BORROW) != 0;
            let caller_keep_unique = !unit.has(flags::PERCEUS_UNIQUE)
                || top_frame(&cx.heap.vm.frames).flags & frame_flags::PERCEUS_CALL != 0;
            let linear_ok = linear_arg0
                && caller_keep_unique
                && perceus_unique
                && (!callee_tree_param0 || tree_return);
            if linear_arg0 && cx.heap.has_unique() {
                let arg0 = cx.heap.vm.registers[base + at + 1];
                if !linear_ok || (!callee_tree_param0 && cx.heap.is_unique_parent_value(arg0)) {
                    cx.heap.saturate_value_rc(arg0);
                }
            }
            let mut active_borrows = false;
            let is_bytecode_callee = matches!(target, Callee::Bytecode(..));
            if cx.heap.has_unique() && borrow_mask != 0 {
                let unsatisfied_borrows =
                    (borrow_mask & !callee_borrow) | if is_bytecode_callee { drop_mask } else { 0 };
                for k in 0..argc.min(8) {
                    if (borrow_mask & (1 << k)) != 0 {
                        let arg = cx.heap.vm.registers[base + at + 1 + k];
                        if (unsatisfied_borrows & (1 << k)) != 0
                            || (!callee_tree_borrow && cx.heap.is_unique_parent_value(arg))
                        {
                            cx.heap.saturate_value_rc(arg);
                        } else if cx.heap.is_unique_value(arg) {
                            active_borrows = true;
                        }
                    }
                }
            }
            let is_string_concat = matches!(target, Callee::Native(Native::StringConcat));
            let unique_ret = (insn.imm & perceus_call::UNIQUE_RETURN) != 0;
            let mut fast_concat_fresh = true;
            let called = if is_string_concat && let Some(first_sid) = this.as_string() {
                let res =
                    ops::string_method_concat_fast(cx, first_sid, base + at + 1, argc, unique_ret)
                        .map(|(v, fresh)| {
                            fast_concat_fresh = fresh;
                            v
                        });
                complete_call(cx, frame_end(frame, unit), res, false)
            } else {
                invoke::<false, false>(
                    cx, frame, unit, function, target, at, this, argc, pc, insn.a, None,
                )
            };
            match called {
                Called::Entered(_) => {
                    let mut extra_flags = 0u8;
                    if linear_ok {
                        extra_flags |= frame_flags::PERCEUS_CALL;
                    }
                    if active_borrows {
                        extra_flags |= frame_flags::PERCEUS_BORROW;
                    }
                    if extra_flags != 0 {
                        frame.flags |= extra_flags;
                        if let Some(top) = cx.heap.vm.frames.last_mut() {
                            top.flags |= extra_flags;
                        }
                    }
                }
                _ => {
                    if unique_ret
                        && is_string_concat
                        && fast_concat_fresh
                        && let Called::Value(val) = called
                        && let Some(sid) = val.as_string()
                        && !cx.heap.strings.get(sid.0).is_atom
                    {
                        let keep_u = !unit.has(flags::PERCEUS_UNIQUE)
                            || frame.flags & frame_flags::PERCEUS_CALL != 0;
                        if keep_u {
                            cx.heap.strings.set_unique_rc(sid.0);
                        }
                    }
                    if linear_ok {
                        let leftover = cx.heap.vm.registers[base + at + 1];
                        cx.heap.vm.registers[base + at + 1] = Value::UNDEFINED;
                        cx.heap.drop_perceus_value(leftover);
                    }
                    if drop_mask != 0 && cx.heap.has_unique() {
                        for k in 0..argc.min(8) {
                            if (drop_mask & (1 << k)) != 0 {
                                let slot = base + at + 1 + k;
                                let v = cx.heap.vm.registers[slot];
                                cx.heap.vm.registers[slot] = Value::UNDEFINED;
                                if !matches!(called, Called::Value(ret) if ret == v)
                                    && !matches!(called, Called::Threw(Throw(th)) if th == v)
                                {
                                    cx.heap.drop_perceus_value(v);
                                }
                            }
                        }
                    }
                    if linear_ok || active_borrows {
                        for k in 0..argc {
                            cx.heap.vm.registers[base + at + 1 + k] = Value::UNDEFINED;
                        }
                    }
                }
            }
            called
        }
        Opcode::NewPerceus => {
            let function = cx.heap.vm.registers[base + b];
            let target = callee(cx.heap, function);
            let site = Some(unit.ic_base as usize + insn.imm as usize);
            let perceus_ctor = match target {
                Callee::Bytecode(obj, bytecode) => {
                    let u = cx.unit(cx.heap.bytecode_unit(bytecode));
                    u.has(flags::PERCEUS_CTOR)
                        && !u.has(flags::DERIVED)
                        && cx.heap.function_record(obj).fields == NONE
                }
                _ => false,
            };
            let called = invoke::<true, false>(
                cx,
                frame,
                unit,
                function,
                target,
                b + 1,
                Value::UNDEFINED,
                insn.c as usize,
                pc,
                insn.a,
                site,
            );
            if perceus_ctor
                && matches!(called, Called::Entered(_))
                && let Some(this_id) = cx.heap.vm.registers[frame.base as usize].as_object()
            {
                cx.heap.objects.set_unique_rc(this_id.index());
            }
            called
        }
        _ => unreachable!("a special call"),
    }
}

/// Read the published frame without keeping a second full activation live.
#[cfg_attr(not(debug_assertions), inline(always))]
fn top_frame(frames: &[Frame]) -> Frame {
    *frames.last().expect("a frame")
}

/// Binding failures are cold; keep message setup outside dispatch.
#[cold]
#[inline(never)]
fn local_binding_error(cx: &mut Cx<'_>, insn: Insn) -> Throw {
    match insn.op {
        Opcode::CheckInit | Opcode::CheckCellInit => {
            key_error(cx, ErrorKind::Reference, insn, "", " is not initialized")
        }
        Opcode::ThrowConstAssign => key_error(cx, ErrorKind::Type, insn, "'", "' is read-only"),
        _ => unreachable!("not a local binding error"),
    }
}

/// Runs the top frame from instruction `pc` until the entry frame returns.
///
/// `regs` is the running frame's window. It borrows the register file, so
/// every arm that calls into the heap copies its operands out first and
/// takes the window again afterwards (`set!`, `write!`, and the common tail).
pub(super) fn run_at(cx: &mut Cx<'_>, start: usize) -> Result<Value, Throw> {
    if cx.heap.vm.count_instructions {
        return run_at_counted(cx, start);
    }
    run_loop::<false>(cx, start)
}

#[cold]
#[inline(never)]
fn run_at_counted(cx: &mut Cx<'_>, start: usize) -> Result<Value, Throw> {
    run_loop::<true>(cx, start)
}

#[inline(always)]
fn run_loop<const COUNT_INSNS: bool>(cx: &mut Cx<'_>, start: usize) -> Result<Value, Throw> {
    let entry = top_frame(&cx.heap.vm.frames);

    // The running unit: borrowed from the code store, or from `held`, which
    // keeps a dynamic unit alive while it runs.
    let mut held: Option<Rc<CodeUnit>> = None;
    let mut unit: &CodeUnit;
    macro_rules! set_unit {
        ($id:expr) => {{
            let id: CodeUnitId = $id;
            unit = if id.is_dynamic() | held.is_some() {
                switch_unit(cx.static_code, cx.heap, &mut held, id)
            } else {
                cx.static_code.get(id)
            };
        }};
    }
    set_unit!(entry.unit);
    let mut code: &[Insn] = &unit.code;
    let mut base = entry.base as usize;
    let mut ic_base = unit.ic_base as usize;
    let mut pc = start;

    macro_rules! window {
        () => {
            window(&mut cx.heap.vm.registers, base)
        };
    }
    let mut regs: &mut Window = window!();
    macro_rules! reg {
        ($register:expr) => {
            regs[$register as usize]
        };
    }
    // Frames remain published for GC and backtraces. Read their fields when
    // needed instead of keeping a second full activation live across dispatch.
    macro_rules! current_frame {
        () => {
            top_frame(&cx.heap.vm.frames)
        };
    }
    macro_rules! load_frame {
        () => {{
            let caller = current_frame!();
            set_unit!(caller.unit);
            code = &unit.code;
            base = caller.base as usize;
            ic_base = unit.ic_base as usize;
            raise_top(cx, frame_end(&caller, unit));
        }};
    }
    // Writes a value computed from the heap, then continues.
    macro_rules! set {
        ($label:lifetime, $register:expr, $value:expr) => {{
            let value: Value = $value;
            regs = window!();
            regs[$register as usize] = value;
            continue $label;
        }};
    }
    // Writes a slow path's result and continues, or evaluates to its throw.
    macro_rules! write {
        ($label:lifetime, $register:expr, $result:expr) => {
            match $result {
                Ok(value) => set!($label, $register, value),
                Err(throw) => Err(throw),
            }
        };
    }
    // Carry the operation from the opcode arm as a constant. A shared arm
    // first mapping Opcode to Arith leaves another hot jump-table dispatch.
    macro_rules! arith {
        ($label:lifetime, $insn:ident, $op:ident, $immediate:expr) => {{
            let $insn = *$insn;
            let x = reg!($insn.b);
            let y = if $immediate {
                Value::int32($insn.int())
            } else {
                reg!($insn.c)
            };
            if let Some(value) = arith_fast(Arith::$op, x, y) {
                reg!($insn.a) = value;
                continue $label;
            }
            write!($label, $insn.a, arith_slow(cx, $insn.op, x, y))
        }};
    }

    // Every taken conditional back-edge polls too. Conversions finish before
    // polling, and an interrupt is attributed to the original branch PC.
    macro_rules! branch {
        ($failure:lifetime, $target:expr) => {{
            let target: usize = $target;
            if target < pc {
                let poll = &mut cx.heap.vm.poll;
                *poll -= 1;
                if *poll == 0 {
                    if let Err(throw) = error::poll_interrupts(cx) {
                        break $failure Err(throw);
                    }
                    pc = target;
                    break $failure Ok(());
                }
            }
            pc = target;
        }};
    }

    // Uncommon calls materialize the caller only for the helper's duration.
    macro_rules! called {
        ($dispatch:lifetime, $restore:lifetime, $insn:ident, $next_frame:ident => $result:expr) => {{
            match $result {
                Called::Entered(next) => {
                    unit = match next {
                        UnitRef::Static(next) => {
                            if held.is_some() {
                                clear_dynamic_unit(&mut held);
                            }
                            next
                        }
                        UnitRef::Dynamic(next) => hold_dynamic_unit(&mut held, next),
                    };
                    code = &unit.code;
                    base = $next_frame.base as usize;
                    ic_base = unit.ic_base as usize;
                    pc = 0;
                    regs = window!();
                    continue $dispatch;
                }
                Called::Value(value) => set!($dispatch, $insn.a, value),
                Called::Threw(throw) => Err(throw),
                Called::Exit(value) => return Ok(value),
                Called::Resume(resume) => break $restore resume,
            }
        }};
    }

    'dispatch: loop {
        // Keep the dispatch descriptor borrowed; operand-heavy arms copy it
        // locally so their inputs can be decoded together.
        let insn = &code[pc];
        pc += 1;
        if COUNT_INSNS {
            cx.heap.vm.executed_instructions += 1;
        }
        let resume = 'restore: {
            let outcome: Result<(), Throw> = 'op: {
                match insn.op {
                    // ---- moves and constants ----
                    Opcode::Mov | Opcode::BorrowReg => {
                        reg!(insn.a) = reg!(insn.b);
                        continue 'dispatch;
                    }
                    Opcode::MoveUnique => {
                        let value = reg!(insn.b);
                        reg!(insn.b) = Value::UNDEFINED;
                        reg!(insn.a) = value;
                        continue 'dispatch;
                    }
                    Opcode::Swap => {
                        regs.swap(insn.a as usize, insn.b as usize);
                        continue 'dispatch;
                    }
                    Opcode::LoadInt => {
                        reg!(insn.a) = Value::int32(insn.int());
                        continue 'dispatch;
                    }
                    Opcode::LoadConst => {
                        let bytecode = current_frame!().bytecode;
                        let constants = cx.heap.payloads.bytecode.get(bytecode.index());
                        debug_assert!(insn.imm < constants.constant_count);
                        reg!(insn.a) = cx.heap.values.get(constants.constants, insn.imm);
                        continue 'dispatch;
                    }
                    Opcode::LoadUndefined => {
                        reg!(insn.a) = Value::UNDEFINED;
                        continue 'dispatch;
                    }
                    Opcode::LoadNull => {
                        reg!(insn.a) = Value::NULL;
                        continue 'dispatch;
                    }
                    Opcode::LoadTrue => {
                        reg!(insn.a) = Value::TRUE;
                        continue 'dispatch;
                    }
                    Opcode::LoadFalse => {
                        reg!(insn.a) = Value::FALSE;
                        continue 'dispatch;
                    }
                    Opcode::LoadEmpty => {
                        reg!(insn.a) = Value::EMPTY;
                        continue 'dispatch;
                    }
                    Opcode::LoadFunction => {
                        reg!(insn.a) = Value::object(current_frame!().function);
                        continue 'dispatch;
                    }
                    Opcode::CheckInit => {
                        if !reg!(insn.a).is_empty() {
                            continue 'dispatch;
                        }
                        Err(local_binding_error(cx, *insn))
                    }
                    Opcode::ThrowConstAssign => Err(local_binding_error(cx, *insn)),

                    // ---- unary operators ----
                    Opcode::Inc => {
                        let insn = *insn;
                        let x = reg!(insn.b);
                        if let Some(i) = x.as_int32()
                            && let Some(value) = i.checked_add(1)
                        {
                            reg!(insn.a) = Value::int32(value);
                            continue 'dispatch;
                        }
                        write!('dispatch, insn.a, ops::unary(cx, Unary::Inc, x))
                    }
                    Opcode::IncGetElem => {
                        let insn = *insn;
                        let x = reg!(insn.b);
                        if let Some(i) = x.as_int32()
                            && let Some(value) = i.checked_add(1)
                        {
                            reg!(insn.a) = Value::int32(value);
                            if let Some(read) = code.get(pc).copied()
                                && read.op == Opcode::GetElem
                                && let (Some(object), Some(index)) =
                                    (reg!(read.b).as_object(), reg!(read.c).as_int32())
                                && index >= 0
                            {
                                let header = cx.heap.objects.get(object.index());
                                let elements = header.elements();
                                if (index as u32) < elements.len
                                    && (header.kind != ObjectKind::Array
                                        || (index as u32) < header.payload)
                                {
                                    let element = cx.heap.values.get(elements, index as u32);
                                    if !element.is_empty() {
                                        pc += 1;
                                        reg!(read.a) = element;
                                        continue 'dispatch;
                                    }
                                } else if header.kind == ObjectKind::TypedArray
                                    && let Some(element) = typed::fast_get_outline(
                                        &cx.heap.payloads.internals,
                                        header.payload,
                                        cx.heap.buffer_epoch,
                                        index as u32,
                                    )
                                {
                                    pc += 1;
                                    reg!(read.a) = element;
                                    continue 'dispatch;
                                }
                            }
                            continue 'dispatch;
                        }
                        write!('dispatch, insn.a, ops::unary(cx, Unary::Inc, x))
                    }
                    Opcode::Dec => {
                        let insn = *insn;
                        let x = reg!(insn.b);
                        if let Some(i) = x.as_int32()
                            && let Some(value) = i.checked_sub(1)
                        {
                            reg!(insn.a) = Value::int32(value);
                            continue 'dispatch;
                        }
                        write!('dispatch, insn.a, ops::unary(cx, Unary::Dec, x))
                    }
                    Opcode::Neg | Opcode::Plus | Opcode::ToNumeric | Opcode::BitNot => {
                        let x = reg!(insn.b);
                        if let Some(value) = unary_fast(insn.op, x) {
                            reg!(insn.a) = value;
                            continue 'dispatch;
                        }
                        let op = match insn.op {
                            Opcode::Neg => Unary::Neg,
                            Opcode::Plus => Unary::Plus,
                            Opcode::ToNumeric => Unary::ToNumeric,
                            _ => Unary::BitNot,
                        };
                        write!('dispatch, insn.a, ops::unary(cx, op, x))
                    }
                    Opcode::Not => {
                        let x = reg!(insn.b);
                        if let Some(value) = x.as_bool() {
                            reg!(insn.a) = Value::bool(!value);
                            continue 'dispatch;
                        }
                        set!('dispatch, insn.a, Value::bool(!ops::to_boolean(cx.heap, x)))
                    }
                    Opcode::TypeOf => {
                        let x = reg!(insn.b);
                        set!('dispatch, insn.a, ops::type_of(cx, x))
                    }
                    // A primitive key converts without side effects: the base
                    // check of `ToPropertyKeyOf` is left to the read.
                    Opcode::ToPropertyKey | Opcode::ToPropertyKeyOf => {
                        let x = reg!(insn.b);
                        if x.is_int32() || x.as_string().is_some() || x.as_symbol().is_some() {
                            reg!(insn.a) = x;
                            continue 'dispatch;
                        }
                        let result = if insn.op == Opcode::ToPropertyKey {
                            ops::to_property_key(cx, x)
                        } else {
                            let base = reg!(insn.c);
                            to_property_key_of(cx, x, base)
                        };
                        write!('dispatch, insn.a, result.map(PropertyKey::to_value))
                    }
                    Opcode::IsUndefinedOrNull => {
                        let x = reg!(insn.b);
                        reg!(insn.a) = Value::bool(x.is_undefined() || x.is_null());
                        continue 'dispatch;
                    }

                    // ---- arithmetic ----
                    Opcode::Add | Opcode::AddI => {
                        let x = reg!(insn.b);
                        let y = if insn.op == Opcode::Add {
                            reg!(insn.c)
                        } else {
                            Value::int32(insn.int())
                        };
                        if let (Some(i), Some(j)) = (x.as_int32(), y.as_int32())
                            && let Some(sum) = i.checked_add(j)
                        {
                            reg!(insn.a) = Value::int32(sum);
                            continue 'dispatch;
                        }
                        if let (Some(f), Some(g)) = (x.as_f64(), y.as_f64()) {
                            reg!(insn.a) = Value::number(f + g);
                            continue 'dispatch;
                        }
                        write!('dispatch, insn.a, ops::add(cx, x, y))
                    }
                    Opcode::Sub | Opcode::SubI => {
                        let x = reg!(insn.b);
                        let y = if insn.op == Opcode::Sub {
                            reg!(insn.c)
                        } else {
                            Value::int32(insn.int())
                        };
                        if let (Some(i), Some(j)) = (x.as_int32(), y.as_int32())
                            && let Some(difference) = i.checked_sub(j)
                        {
                            reg!(insn.a) = Value::int32(difference);
                            continue 'dispatch;
                        }
                        if let (Some(f), Some(g)) = (x.as_f64(), y.as_f64()) {
                            reg!(insn.a) = Value::number(f - g);
                            continue 'dispatch;
                        }
                        write!('dispatch, insn.a, ops::arith(cx, Arith::Sub, x, y))
                    }
                    Opcode::Mul | Opcode::MulI => {
                        arith!('dispatch, insn, Mul, insn.op == Opcode::MulI)
                    }
                    Opcode::Div => arith!('dispatch, insn, Div, false),
                    Opcode::Mod => arith!('dispatch, insn, Mod, false),
                    Opcode::Pow => arith!('dispatch, insn, Pow, false),
                    Opcode::Shl | Opcode::ShlI => {
                        arith!('dispatch, insn, Shl, insn.op == Opcode::ShlI)
                    }
                    Opcode::Sar | Opcode::SarI => {
                        arith!('dispatch, insn, Sar, insn.op == Opcode::SarI)
                    }
                    Opcode::Shr | Opcode::ShrI => {
                        arith!('dispatch, insn, Shr, insn.op == Opcode::ShrI)
                    }
                    Opcode::BitAnd | Opcode::BitAndI => {
                        arith!('dispatch, insn, BitAnd, insn.op == Opcode::BitAndI)
                    }
                    Opcode::BitOr | Opcode::BitOrI => {
                        arith!('dispatch, insn, BitOr, insn.op == Opcode::BitOrI)
                    }
                    Opcode::BitXor | Opcode::BitXorI => {
                        arith!('dispatch, insn, BitXor, insn.op == Opcode::BitXorI)
                    }

                    // ---- single-precision `f32` unboxed register operations ----
                    #[cfg(feature = "f32")]
                    Opcode::F32Binary => {
                        use crate::bytecode::f32_binary;
                        let (b, c) = (reg!(insn.b), reg!(insn.c));
                        reg!(insn.a) = match insn.int() {
                            f32_binary::ADD => reg_from_f32(f32_from_reg(b) + f32_from_reg(c)),
                            f32_binary::SUB => reg_from_f32(f32_from_reg(b) - f32_from_reg(c)),
                            f32_binary::MUL => reg_from_f32(f32_from_reg(b) * f32_from_reg(c)),
                            f32_binary::DIV => reg_from_f32(f32_from_reg(b) / f32_from_reg(c)),
                            _ => math_f32_binary(insn.int(), b, c),
                        };
                        continue 'dispatch;
                    }
                    #[cfg(feature = "f32")]
                    Opcode::F32Unary => {
                        use crate::bytecode::f32_unary;
                        let b = reg!(insn.b);
                        let out = match insn.int() {
                            f32_unary::TO_F32 => match fast_to_f32(b) {
                                Some(bits) => bits,
                                None => break 'op slow_f32_op(cx, unit, *insn),
                            },
                            f32_unary::FROM_F32 => box_f32(f32_from_reg(b)),
                            f32_unary::TO_I32 => {
                                Value::int32(crate::float::f32_to_int32(f32_from_reg(b)))
                            }
                            f32_unary::NEG => reg_from_f32(-f32_from_reg(b)),
                            f32_unary::SQRT => reg_from_f32(crate::float::sqrtf(f32_from_reg(b))),
                            _ => math_f32_unary(insn.int(), b),
                        };
                        reg!(insn.a) = out;
                        continue 'dispatch;
                    }
                    #[cfg(feature = "f32")]
                    Opcode::F32Cmp => {
                        reg!(insn.a) = Value::bool(
                            (insn.imm as u8 & order_f32(reg!(insn.b), reg!(insn.c))) != 0,
                        );
                        continue 'dispatch;
                    }
                    #[cfg(feature = "f32")]
                    Opcode::JCmpF32 => {
                        if (insn.c & order_f32(reg!(insn.a), reg!(insn.b))) != 0 {
                            branch!('op, insn.imm as usize);
                        }
                        continue 'dispatch;
                    }
                    #[cfg(feature = "f32")]
                    Opcode::GetF32Elem => {
                        if let Some(bits) = fast_get_f32_elem(
                            &cx.heap.objects,
                            &cx.heap.payloads.internals,
                            cx.heap.buffer_epoch,
                            reg!(insn.b),
                            reg!(insn.c),
                        ) {
                            reg!(insn.a) = bits;
                            continue 'dispatch;
                        }
                        slow_f32_op(cx, unit, *insn)
                    }
                    #[cfg(feature = "f32")]
                    Opcode::SetF32Elem => {
                        if fast_set_f32_elem(
                            &cx.heap.objects,
                            &mut cx.heap.payloads.internals,
                            cx.heap.buffer_epoch,
                            reg!(insn.a),
                            reg!(insn.b),
                            reg!(insn.c),
                        ) {
                            continue 'dispatch;
                        }
                        slow_f32_op(cx, unit, *insn)
                    }

                    // ---- comparisons as values ----
                    Opcode::Lt
                    | Opcode::Lte
                    | Opcode::Gt
                    | Opcode::Gte
                    | Opcode::Eq
                    | Opcode::Neq
                    | Opcode::StrictEq
                    | Opcode::StrictNeq => {
                        let (x, y) = (reg!(insn.b), reg!(insn.c));
                        if let Some(order) = order(x, y) {
                            reg!(insn.a) = Value::bool(JUMP_MASKS[insn.op as usize] & order != 0);
                            continue 'dispatch;
                        }
                        let (test, when) = test_of(insn.op);
                        write!('dispatch,
                            insn.a,
                            test.slow(cx, x, y).map(|holds| Value::bool(holds == when))
                        )
                    }
                    Opcode::InstanceOf => {
                        let (x, y) = (reg!(insn.b), reg!(insn.c));
                        write!('dispatch, insn.a, ops::instance_of(cx, x, y).map(Value::bool))
                    }
                    Opcode::In => {
                        let (x, y) = (reg!(insn.b), reg!(insn.c));
                        write!('dispatch, insn.a, ops::has_property(cx, x, y).map(Value::bool))
                    }

                    // ---- control ----
                    Opcode::Jmp => {
                        pc = insn.imm as usize;
                        continue 'dispatch;
                    }
                    Opcode::JmpBack => {
                        let poll = &mut cx.heap.vm.poll;
                        *poll -= 1;
                        if *poll == 0 {
                            if let Err(throw) = error::poll_interrupts(cx) {
                                break 'op Err(throw);
                            }
                            pc = insn.imm as usize;
                            break 'op Ok(());
                        }
                        pc = insn.imm as usize;
                        continue 'dispatch;
                    }
                    Opcode::JTrue | Opcode::JFalse => {
                        let x = reg!(insn.a);
                        let truthy = match x.as_bool() {
                            Some(value) => value,
                            None => {
                                let truthy = ops::to_boolean(cx.heap, x);
                                regs = window!();
                                truthy
                            }
                        };
                        if truthy == (insn.op == Opcode::JTrue) {
                            branch!('op, insn.imm as usize);
                        }
                        continue 'dispatch;
                    }
                    Opcode::JUndefinedOrNull => {
                        let x = reg!(insn.a);
                        if x.is_undefined() || x.is_null() {
                            branch!('op, insn.imm as usize);
                        }
                        continue 'dispatch;
                    }
                    Opcode::Gosub => {
                        reg!(insn.a) = Value::int32(pc as i32);
                        pc = insn.imm as usize;
                        continue 'dispatch;
                    }
                    Opcode::Ret => {
                        if let Some(next_pc) = reg!(insn.a)
                            .as_int32()
                            .and_then(|idx| usize::try_from(idx).ok())
                            .filter(|&idx| idx < code.len())
                        {
                            pc = next_pc;
                            continue 'dispatch;
                        }
                        Err(invalid_return_target(cx))
                    }
                    Opcode::JLt
                    | Opcode::JLte
                    | Opcode::JGt
                    | Opcode::JGte
                    | Opcode::JNlt
                    | Opcode::JNlte
                    | Opcode::JNgt
                    | Opcode::JNgte
                    | Opcode::JEq
                    | Opcode::JNeq
                    | Opcode::JStrictEq
                    | Opcode::JStrictNeq
                    | Opcode::JLtI
                    | Opcode::JLteI
                    | Opcode::JGtI
                    | Opcode::JGteI
                    | Opcode::JNltI
                    | Opcode::JNlteI
                    | Opcode::JNgtI
                    | Opcode::JNgteI
                    | Opcode::JEqI
                    | Opcode::JNeqI
                    | Opcode::JStrictEqI
                    | Opcode::JStrictNeqI => {
                        let insn = *insn;
                        let mask = JUMP_MASKS[insn.op as usize];
                        let x = reg!(insn.a);
                        let y = if mask & IMMEDIATE != 0 {
                            Value::int32(insn.short().into())
                        } else {
                            reg!(insn.b)
                        };
                        let taken = match order(x, y) {
                            Some(order) => mask & order != 0,
                            None => {
                                let (test, when) = jump_of(insn.op);
                                match test.slow(cx, x, y) {
                                    Ok(holds) => {
                                        regs = window!();
                                        holds == when
                                    }
                                    Err(throw) => break 'op Err(throw),
                                }
                            }
                        };
                        if taken {
                            branch!('op, insn.imm as usize);
                        }
                        continue 'dispatch;
                    }

                    // ---- properties ----
                    Opcode::GetField => {
                        let insn = *insn;
                        // The hit reads the heap's arenas as fields, disjoint from
                        // the register file, so the window stays.
                        let object = reg!(insn.b);
                        let site = ic_base + insn.c as usize;
                        let entry = cx.heap.ics.entries[site];
                        let heap = &cx.heap.objects;
                        if let Some(value) = ic::get_hit(
                            heap,
                            &cx.heap.cells,
                            &cx.heap.values,
                            &cx.heap.strings,
                            entry,
                            object,
                        ) {
                            reg!(insn.a) = value;
                            cx.heap.ics.count_hit(IcKind::Get);
                            continue 'dispatch;
                        }
                        let fill = insn.c != FIELD_NO_SITE;
                        write!('dispatch, insn.a, property::get_cached(cx, object, insn.key(), site, fill))
                    }
                    Opcode::SetField => {
                        let insn = *insn;
                        // The arenas are borrowed as in `GetField`.
                        let (object, value) = (reg!(insn.a), reg!(insn.b));
                        let site = ic_base + insn.c as usize;
                        let entry = cx.heap.ics.entries[site];
                        if ic::set_hit(
                            &mut cx.heap.objects,
                            &cx.heap.cells,
                            &mut cx.heap.values,
                            entry,
                            object,
                            value,
                        ) {
                            cx.heap.ics.count_hit(IcKind::Set);
                            continue 'dispatch;
                        }
                        let fill = insn.c != FIELD_NO_SITE;
                        property::set_cached(
                            cx,
                            object,
                            insn.key(),
                            value,
                            unit.has(flags::STRICT),
                            site,
                            fill,
                        )
                    }
                    Opcode::GetElem => {
                        let insn = *insn;
                        let (object, key) = (reg!(insn.b), reg!(insn.c));
                        if let (Some(target), Some(index)) = (object.as_object(), key.as_int32())
                            && index >= 0
                        {
                            let header = cx.heap.objects.get(target.index());
                            let elements = header.elements();
                            if (index as u32) < elements.len
                                && (header.kind != ObjectKind::Array
                                    || (index as u32) < header.payload)
                            {
                                let element = cx.heap.values.get(elements, index as u32);
                                if !element.is_empty() {
                                    reg!(insn.a) = element;
                                    continue 'dispatch;
                                }
                            }
                            // A typed array's element.
                            if header.kind == ObjectKind::TypedArray
                                && let Some(element) = typed::fast_get(
                                    &cx.heap.payloads.internals,
                                    header.payload,
                                    cx.heap.buffer_epoch,
                                    index as u32,
                                )
                            {
                                reg!(insn.a) = element;
                                continue 'dispatch;
                            }
                        }
                        let result = property::get_computed(cx, object, key);
                        write!('dispatch, insn.a, result)
                    }
                    Opcode::SetElem => {
                        let insn = *insn;
                        let (object, key, value) = (reg!(insn.a), reg!(insn.b), reg!(insn.c));
                        if let (Some(target), Some(index)) = (object.as_object(), key.as_int32())
                            && index >= 0
                        {
                            let header = cx.heap.objects.get(target.index());
                            let elements = header.elements();
                            // An `arguments` object's mapped indices go through
                            // its cells: only arrays and ordinary objects take the
                            // dense write.
                            if header.kind == ObjectKind::TypedArray {
                                if typed::fast_set(
                                    &mut cx.heap.payloads.internals,
                                    header.payload,
                                    cx.heap.buffer_epoch,
                                    index as u32,
                                    value,
                                ) {
                                    continue 'dispatch;
                                }
                            } else {
                                let length = match header.kind {
                                    ObjectKind::Array => header.payload,
                                    ObjectKind::Ordinary => elements.len,
                                    _ => 0,
                                };
                                // A hole defers to the chain unless no prototype
                                // can intercept it.
                                if (index as u32) < elements.len.min(length)
                                    && (cx.heap.holes_writable
                                        || !cx.heap.values.get(elements, index as u32).is_empty())
                                {
                                    cx.heap.values.set(elements, index as u32, value);
                                    continue 'dispatch;
                                }
                            }
                        }
                        ops::to_property_key(cx, key).and_then(|key| {
                            property::set(cx, object, key, value, unit.has(flags::STRICT))
                        })
                    }
                    Opcode::DeleteElem => {
                        let (object, key) = (reg!(insn.b), reg!(insn.c));
                        let result = ops::to_property_key(cx, key).and_then(|key| {
                            property::delete(cx, object, key, unit.has(flags::STRICT))
                        });
                        write!('dispatch, insn.a, result.map(Value::bool))
                    }

                    // ---- globals ----
                    Opcode::GetGlobal | Opcode::GetGlobalOrUndefined => {
                        // One generation compare and a load.
                        let site = ic_base + global_site(*insn);
                        let entry = cx.heap.ics.entries[site];
                        if entry.w0 == cx.heap.global_generation {
                            let start = cx.heap.objects.get(entry.w3).slots_start;
                            reg!(insn.a) = cx.heap.values.get_at(start + entry.w1);
                            cx.heap.ics.count_hit(IcKind::Global);
                            continue 'dispatch;
                        }
                        write!('dispatch, insn.a, get_global(cx, *insn, site))
                    }
                    Opcode::SetGlobal => {
                        let value = reg!(insn.a);
                        let site = ic_base + global_site(*insn);
                        let entry = cx.heap.ics.entries[site];
                        if entry.w0 == cx.heap.global_generation
                            && entry.w2 & u32::from(PropertyFlags::WRITABLE) != 0
                        {
                            let start = cx.heap.objects.get(entry.w3).slots_start;
                            cx.heap.values.set_at(start + entry.w1, value);
                            cx.heap.ics.count_hit(IcKind::Global);
                            continue 'dispatch;
                        }
                        set_global(cx, *insn, value, unit.has(flags::STRICT), site)
                    }
                    Opcode::DefineGlobal => {
                        let value = reg!(insn.a);
                        let configurable = insn.b & global_flags::EVAL != 0;
                        define_global(cx, insn.key(), value, true, configurable)
                    }
                    Opcode::DeclareGlobal
                    | Opcode::DeclareGlobalLet
                    | Opcode::DeclareGlobalConst
                    | Opcode::CheckGlobalVar
                    | Opcode::CheckGlobalLexical => declare_global(cx, *insn),
                    Opcode::DeleteGlobal => {
                        write!('dispatch, insn.a, delete_global(cx, insn.key()))
                    }

                    // ---- captured bindings ----
                    Opcode::NewCell => {
                        let value = reg!(insn.b);
                        write!('dispatch, insn.a, new_cell(cx, value))
                    }
                    Opcode::NewCellEmpty => write!('dispatch, insn.a, new_cell(cx, Value::EMPTY)),
                    Opcode::LoadCell => {
                        if let Some(slot) = try_scope_slot0(&cx.heap.objects, reg!(insn.b)) {
                            reg!(insn.a) = cx.heap.values.get_at(slot);
                            continue 'dispatch;
                        }
                        Err(invalid_cell_operand(cx))
                    }
                    Opcode::StoreCell => {
                        if let Some(slot) = try_scope_slot0(&cx.heap.objects, reg!(insn.a)) {
                            cx.heap.values.set_at(slot, reg!(insn.b));
                            continue 'dispatch;
                        }
                        Err(invalid_cell_operand(cx))
                    }
                    Opcode::CheckCellInit => {
                        if let Some(slot) = try_scope_slot0(&cx.heap.objects, reg!(insn.a)) {
                            if !cx.heap.values.get_at(slot).is_empty() {
                                continue 'dispatch;
                            }
                            Err(local_binding_error(cx, *insn))
                        } else {
                            Err(invalid_cell_operand(cx))
                        }
                    }
                    Opcode::LoadCaptured => {
                        if let Some(slot) = try_captured_cell_slot0(
                            &cx.heap.objects,
                            &cx.heap.payloads.functions,
                            &cx.heap.values,
                            current_frame!().function,
                            insn.imm,
                        ) {
                            reg!(insn.a) = cx.heap.values.get_at(slot);
                            continue 'dispatch;
                        }
                        Err(invalid_cell_operand(cx))
                    }
                    Opcode::StoreCaptured => {
                        let value = reg!(insn.a);
                        if let Some(slot) = try_captured_cell_slot0(
                            &cx.heap.objects,
                            &cx.heap.payloads.functions,
                            &cx.heap.values,
                            current_frame!().function,
                            insn.imm,
                        ) {
                            cx.heap.values.set_at(slot, value);
                            continue 'dispatch;
                        }
                        Err(invalid_cell_operand(cx))
                    }

                    Opcode::GetPackedSlot => {
                        let obj = reg!(insn.b);
                        let val = if obj.as_struct().is_some() {
                            let v = cx
                                .heap
                                .packed
                                .fast_get_slot_or_empty(obj, insn.c, insn.key());
                            if !v.is_empty() {
                                reg!(insn.a) = v;
                                continue 'dispatch;
                            }
                            super::packed_op::fast_get_packed_struct_mega(
                                &cx.heap.ics,
                                &cx.heap.packed,
                                obj,
                                *insn,
                            )
                        } else {
                            super::packed_op::fast_get_packed_object_mega(
                                &cx.heap.objects,
                                &cx.heap.values,
                                &cx.heap.ics,
                                obj,
                                *insn,
                            )
                        };
                        if !val.is_empty() {
                            reg!(insn.a) = val;
                            continue 'dispatch;
                        }
                        rare_op(cx, unit, *insn)
                    }
                    Opcode::SetPackedSlot => {
                        if super::packed_op::fast_set_packed_slot(
                            &mut cx.heap.packed,
                            reg!(insn.a),
                            reg!(insn.b),
                            *insn,
                        ) {
                            continue 'dispatch;
                        }
                        rare_op(cx, unit, *insn)
                    }
                    Opcode::InitField => {
                        if super::packed_op::fast_init_field(
                            &cx.heap.objects,
                            &cx.heap.shapes,
                            &mut cx.heap.values,
                            &cx.heap.packed,
                            regs,
                            *insn,
                        ) {
                            continue 'dispatch;
                        }
                        rare_op(cx, unit, *insn)
                    }

                    // ---- rare forms, out of line ----
                    Opcode::NewSpill
                    | Opcode::ClearCell
                    | Opcode::CloseCell
                    | Opcode::DefineField
                    | Opcode::DefineElem
                    | Opcode::LoadSlot
                    | Opcode::StoreSlot
                    | Opcode::NewArguments
                    | Opcode::Rest
                    | Opcode::NewRegExp
                    | Opcode::NewArrayK
                    | Opcode::NewObjectLit
                    | Opcode::FinishObjectLit
                    | Opcode::ForInStart
                    | Opcode::AppendSpread
                    | Opcode::CheckCtor
                    | Opcode::LoadHomeObject
                    | Opcode::ToObject
                    | Opcode::SetProto
                    | Opcode::DefineMethod
                    | Opcode::DefineMethodComputed
                    | Opcode::SetFunctionName
                    | Opcode::ThrowType
                    | Opcode::ThrowReference
                    | Opcode::ImportCall
                    | Opcode::ConcatN
                    | Opcode::DropReg
                    | Opcode::EscapeReg
                    | Opcode::ReuseObjectLit
                    | Opcode::IsUniqueSpread
                    | Opcode::ReuseSpreadLit
                    | Opcode::NewPackedStruct
                    | Opcode::ReusePackedStruct
                    | Opcode::TakeUniqueSlot
                    | Opcode::TakeUniqueElem
                    | Opcode::ReuseArrayWith
                    | Opcode::ReuseArrayOp
                    | Opcode::IsUniqueFieldSpread => rare_op(cx, unit, *insn),
                    Opcode::IterStart
                    | Opcode::IterNext
                    | Opcode::IterClose
                    | Opcode::IterCloseThrow
                    | Opcode::IterCallNext
                    | Opcode::IterCall
                    | Opcode::IterCheckObject
                    | Opcode::IterStartAsync
                    | Opcode::IterNextRaw
                    | Opcode::IterResult => {
                        let frame = current_frame!();
                        super::iter::iter_op(cx, &frame, *insn)
                    }
                    Opcode::MakeClass
                    | Opcode::InstallFields
                    | Opcode::InitFields
                    | Opcode::RunStaticInit
                    | Opcode::CallStaticBlock
                    | Opcode::GetSuper
                    | Opcode::GetSuperValue
                    | Opcode::PutSuperValue
                    | Opcode::InitDerived
                    | Opcode::InitThis
                    | Opcode::InitThisCell
                    | Opcode::InitThisCaptured
                    | Opcode::CheckDerivedReturn
                    | Opcode::NewPrivateName
                    | Opcode::SetHomeObject
                    | Opcode::NamePrivateMethod
                    | Opcode::GetPrivate
                    | Opcode::PutPrivate
                    | Opcode::DefinePrivate
                    | Opcode::PrivateIn
                    | Opcode::GetPrivateMethod
                    | Opcode::CallPrivateGetter
                    | Opcode::CallPrivateSetter
                    | Opcode::PrivateBrandIn
                    | Opcode::CopyData
                    | Opcode::CopyDataExcluded
                    | Opcode::GlobalRef
                    | Opcode::GetRef
                    | Opcode::PutRef => {
                        let frame = current_frame!();
                        super::class::class_op(cx, &frame, unit, *insn)
                    }
                    Opcode::ForInNext => {
                        let iterator = reg!(insn.b);
                        match property::for_in_next(cx, iterator) {
                            Ok(Some(key)) => {
                                pc = insn.imm as usize;
                                set!('dispatch, insn.a, key)
                            }
                            Ok(None) => Ok(()),
                            Err(throw) => Err(throw),
                        }
                    }

                    // ---- allocation ----
                    Opcode::NewObject => {
                        let prototype = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
                        let slots = if insn.imm == 0 {
                            MIN_OPEN_SLOTS
                        } else {
                            insn.imm
                        };
                        match cx
                            .heap
                            .alloc_object(ObjectKind::Ordinary, Some(prototype), slots)
                        {
                            Ok(object) => set!('dispatch, insn.a, Value::object(object)),
                            Err(error) => Err(error::heap_error(cx, error)),
                        }
                    }
                    Opcode::NewArray => write!('dispatch, insn.a, new_array(cx, base, *insn)),
                    Opcode::MakeClosure => {
                        write!('dispatch, insn.a, make_closure(cx, unit, insn.imm))
                    }

                    // ---- calls ----
                    Opcode::Call
                    | Opcode::CallMethod
                    | Opcode::New
                    | Opcode::CallSpread
                    | Opcode::NewSpread
                    | Opcode::CallPerceus
                    | Opcode::NewPerceus => {
                        let mut next_frame;
                        let result = if matches!(insn.op, Opcode::Call | Opcode::CallMethod) {
                            let b = insn.b as usize;
                            let method = insn.op == Opcode::CallMethod;
                            let at = b + usize::from(method);
                            let function = regs[at];
                            let this = if method { regs[b] } else { Value::UNDEFINED };
                            let target = if let Some(object) = function.as_object()
                                && cx.heap.object_kind(object) == ObjectKind::Function
                            {
                                let record = cx.heap.function_record(object);
                                if record.bytecode != NONE {
                                    let bytecode = BytecodeId(record.bytecode);
                                    let id = cx.heap.bytecode_unit(bytecode);
                                    if !id.is_dynamic() {
                                        let (next, plan) = cx.static_code.call_entry(id);
                                        let next_base = base + at;
                                        if !matches!(
                                            plan,
                                            crate::bytecode::call_plan::CallPlan::None
                                        ) {
                                            let value = call_plan::value(
                                                cx,
                                                next,
                                                plan,
                                                next_base,
                                                insn.c as usize,
                                                this,
                                                object,
                                            );
                                            if !value.is_empty() {
                                                set!('dispatch, insn.a, value)
                                            }
                                        }
                                        match prepare_frame(
                                            cx,
                                            next,
                                            next_base,
                                            insn.c as usize,
                                            this,
                                            object,
                                        ) {
                                            Ok(end) => {
                                                let next_frame = Frame {
                                                    unit: id,
                                                    function: object,
                                                    bytecode,
                                                    base: next_base as u32,
                                                    return_pc: pc as u32,
                                                    return_dst: (base + insn.a as usize) as u32,
                                                    argc: u32::from(insn.c),
                                                    flags: 0,
                                                };
                                                cx.heap.vm.push_frame(next_frame);
                                                cx.heap.vm.top = end;
                                                if held.is_some() {
                                                    clear_dynamic_unit(&mut held);
                                                }
                                                unit = next;
                                                code = &unit.code;
                                                base = next_base;
                                                ic_base = unit.ic_base as usize;
                                                pc = 0;
                                                regs = window!();
                                                continue 'dispatch;
                                            }
                                            Err(throw) => {
                                                match entry_failed(cx, next, throw, false) {
                                                    Ok(value) => set!('dispatch, insn.a, value),
                                                    Err(throw) => break 'op Err(throw),
                                                }
                                            }
                                        }
                                    }
                                    Callee::Bytecode(object, bytecode)
                                } else {
                                    match Native::from_index(record.native) {
                                        Some(native) => Callee::Native(native),
                                        None => Callee::NotCallable,
                                    }
                                }
                            } else {
                                Callee::NotCallable
                            };
                            next_frame = current_frame!();
                            invoke::<false, false>(
                                cx,
                                &mut next_frame,
                                unit,
                                function,
                                target,
                                at,
                                this,
                                insn.c as usize,
                                pc,
                                insn.a,
                                None,
                            )
                        } else {
                            next_frame = current_frame!();
                            special_call(cx, &mut next_frame, unit, *insn, pc)
                        };
                        called!('dispatch, 'restore, insn, next_frame => result)
                    }
                    Opcode::Return => {
                        let value = reg!(insn.a);
                        let frame = cx.heap.vm.frames.pop().expect("a returning frame");
                        // A plain call's frame (not an entry, a construction or
                        // a tail call) returns to the frame below, loaded once;
                        // the backtrace's `VIA_*` marks do not matter here.
                        if frame.flags
                            & (frame_flags::ENTRY
                                | frame_flags::CONSTRUCT
                                | frame_flags::TAIL
                                | frame_flags::PERCEUS_CALL
                                | frame_flags::PERCEUS_BORROW)
                            == 0
                        {
                            break 'restore Resume {
                                pc: frame.return_pc,
                                dst: frame.return_dst,
                                value,
                            };
                        }
                        match finish_popped_return(cx, frame, value) {
                            Returned::Exit(value) => return Ok(value),
                            Returned::Resume(resume) => break 'restore resume,
                        }
                    }
                    Opcode::Throw => Err(Throw(reg!(insn.a))),

                    // ---- suspension, out of line ----
                    Opcode::InitialYield
                    | Opcode::AsyncStart
                    | Opcode::Yield
                    | Opcode::YieldStar
                    | Opcode::Await => match suspend_op(cx, unit, *insn, pc) {
                        Ok(Returned::Exit(value)) => return Ok(value),
                        Ok(Returned::Resume(resume)) => break 'restore resume,
                        Err(throw) => Err(throw),
                    },
                }
            };

            // A slow path finished: continue 'dispatch, or unwind its throw.
            let Err(Throw(thrown)) = outcome else {
                regs = window!();
                continue 'dispatch;
            };
            // Place the fault before unwinding removes any backtrace frames.
            error::place_frame(cx, thrown, unit, (pc - 1) as u32);
            if cx.heap.vm.interrupted {
                return Err(unwind_uncatchable(cx, thrown));
            }
            break 'restore unwind_catchable(cx, thrown, pc - 1)?;
        };
        load_frame!();
        cx.heap.vm.registers[resume.dst as usize] = resume.value;
        pc = resume.pc as usize;
        regs = window!();
    }
}

/// Handler search is cold. No allocation occurs while frames are popped;
/// the shared continuation restores the handler's roots before writing its value.
#[cold]
#[inline(never)]
fn unwind_catchable(cx: &mut Cx<'_>, thrown: Value, mut at: usize) -> Result<Resume, Throw> {
    if cx.heap.has_unique() {
        cx.heap.saturate_value_rc(thrown);
    }
    loop {
        let frame = top_frame(&cx.heap.vm.frames);
        let unit = cx.unit(frame.unit);
        if let Some(handler) = unit
            .handlers
            .iter()
            .find(|handler| handler.start as usize <= at && at < handler.end as usize)
        {
            return Ok(Resume {
                pc: handler.target,
                dst: frame.base + u32::from(handler.register),
                value: thrown,
            });
        }
        let done = cx.heap.vm.pop_frame().expect("an unwinding frame");
        if done.flags & frame_flags::PERCEUS_CALL != 0 {
            let slot = done.base as usize + 1;
            if slot < cx.heap.vm.registers.len() {
                let leftover = cx.heap.vm.registers[slot];
                cx.heap.vm.registers[slot] = Value::UNDEFINED;
                if leftover != thrown {
                    cx.heap.drop_perceus_value(leftover);
                }
            }
        }
        if done.flags & frame_flags::CONSTRUCT != 0 && cx.heap.objects.has_unique() {
            let slot = done.base as usize;
            if slot < cx.heap.vm.registers.len() {
                let this = cx.heap.vm.registers[slot];
                cx.heap.vm.registers[slot] = Value::UNDEFINED;
                if this != thrown {
                    cx.heap.drop_perceus_value(this);
                }
            }
        }
        if (done.flags & (frame_flags::PERCEUS_CALL | frame_flags::PERCEUS_BORROW) != 0)
            || cx.heap.has_unique()
        {
            clear_popped_frame_window(cx, &done);
        }
        if done.flags & frame_flags::ENTRY != 0 {
            return Err(Throw(thrown));
        }
        let caller = top_frame(&cx.heap.vm.frames);
        let caller_unit = cx.unit(caller.unit);
        raise_top(cx, frame_end(&caller, &caller_unit));
        at = done.return_pc as usize - 1;
    }
}

/// The unwinding of an uncatchable throw (an interrupt): every frame of
/// this run, up to and including its entry frame, is popped without a
/// handler search.
#[cold]
#[inline(never)]
fn unwind_uncatchable(cx: &mut Cx<'_>, thrown: Value) -> Throw {
    if cx.heap.has_unique() {
        cx.heap.saturate_value_rc(thrown);
    }
    while let Some(done) = cx.heap.vm.pop_frame() {
        if done.flags & frame_flags::PERCEUS_CALL != 0 {
            let slot = done.base as usize + 1;
            if slot < cx.heap.vm.registers.len() {
                let leftover = cx.heap.vm.registers[slot];
                cx.heap.vm.registers[slot] = Value::UNDEFINED;
                if leftover != thrown {
                    cx.heap.drop_perceus_value(leftover);
                }
            }
        }
        if done.flags & frame_flags::CONSTRUCT != 0 && cx.heap.objects.has_unique() {
            let slot = done.base as usize;
            if slot < cx.heap.vm.registers.len() {
                let this = cx.heap.vm.registers[slot];
                cx.heap.vm.registers[slot] = Value::UNDEFINED;
                if this != thrown {
                    cx.heap.drop_perceus_value(this);
                }
            }
        }
        if (done.flags & (frame_flags::PERCEUS_CALL | frame_flags::PERCEUS_BORROW) != 0)
            || cx.heap.has_unique()
        {
            clear_popped_frame_window(cx, &done);
        }
        if done.flags & frame_flags::ENTRY != 0 {
            break;
        }
    }
    Throw(thrown)
}

/// `NewArray a, b, imm`: an array of the `imm` registers from `b` (`c`: 0 = safe,
/// 1 = leaf unique, 2 = tree parent).
#[inline(never)]
fn new_array(cx: &mut Cx<'_>, base: usize, insn: Insn) -> Result<Value, Throw> {
    let tracked = if insn.c == 0 {
        false
    } else {
        let frame = top_frame(&cx.heap.vm.frames);
        let unit = cx.unit(frame.unit);
        !unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0
    };
    let tree_mode = insn.c == 2;
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
    let array = cx
        .heap
        .alloc_array(Some(prototype), insn.imm)
        .map_err(|error| error::heap_error(cx, error))?;
    let first = base + insn.b as usize;
    let heap = &mut *cx.heap;
    let elements = heap.header(array).elements();
    let mut has_unique_child = false;
    for index in 0..insn.imm {
        let reg_idx = first + index as usize;
        let value = heap.vm.registers[reg_idx];
        if tree_mode && heap.is_unique_value(value) {
            heap.vm.registers[reg_idx] = Value::UNDEFINED;
            if tracked {
                has_unique_child = true;
            } else {
                heap.saturate_value_rc(value);
            }
        } else if !tracked {
            heap.saturate_value_rc(value);
        }
        heap.values.set(elements, index, value);
    }
    heap.set_array_length(array, insn.imm);
    if tracked {
        heap.objects.set_unique_rc(array.0);
        if has_unique_child {
            heap.objects.mark_unique_parent(array.0);
        }
    }
    Ok(Value::object(array))
}

fn new_array_constants(cx: &mut Cx<'_>, bytecode: BytecodeId, insn: Insn) -> Result<Value, Throw> {
    let count = u32::from(u16::from_le_bytes([insn.b, insn.c]));
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayPrototype);
    let array = cx
        .heap
        .alloc_array(Some(prototype), count)
        .map_err(|error| error::heap_error(cx, error))?;
    let heap = &mut *cx.heap;
    let elements = heap.header(array).elements();
    for index in 0..count {
        let value = heap.bytecode_constant(bytecode, insn.imm + index);
        heap.values.set(elements, index, value);
    }
    heap.set_array_length(array, count);
    Ok(Value::object(array))
}

fn new_object_literal(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<Value, Throw> {
    let count = insn.imm;
    let prototype = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
    let object = cx
        .heap
        .alloc_object(ObjectKind::Ordinary, Some(prototype), count)
        .map_err(|error| error::heap_error(cx, error))?;
    // Allocation may collect and clear the weak shape. Read it afterwards.
    let site = unit.ic_base as usize + insn.c as usize;
    let entry = cx.heap.ics.entry(site);
    if insn.c != FIELD_NO_SITE && entry.is_filled() {
        cx.heap.objects.get_mut(object.0).shape = ShapeId(entry.w0);
        cx.heap.ics.count_hit(IcKind::Literal);
    }
    if insn.b != 0
        && (!unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0)
    {
        cx.heap.objects.set_unique_rc(object.0);
    }
    Ok(Value::object(object))
}

/// Perceus `DropReuse` literal (`Opcode::ReuseObjectLit`): reuses the dying
/// candidate object in `b` in-place when `rc == 1` and ordinary/extensible,
/// otherwise drops `b` and allocates a fresh literal initialized from the
/// `count` values at `a .. a + count`.
#[inline(never)]
fn reuse_object_literal(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<Value, Throw> {
    let count = (insn.imm >> 24) as usize;
    let tree_mode = (insn.imm & crate::bytecode::REUSE_TREE_FLAG) != 0;
    let pool_start = insn.imm & crate::bytecode::REUSE_POOL_MASK;
    let base = frame.base as usize;
    let dst = base + insn.a as usize;
    let cand_reg = base + insn.b as usize;
    let candidate = cx.heap.vm.registers[cand_reg];
    cx.heap.vm.registers[cand_reg] = Value::UNDEFINED;

    let keep_unique =
        !unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0;

    // Copy/sanitize field values: in tree mode with `keep_unique`, preserve
    // `MaybeUnique`/`UniqueParent` child ownership linearly instead of saturating.
    let mut vals = [Value::UNDEFINED; crate::bytecode::MAX_REUSE_FIELDS];
    let mut has_unique_child = false;
    for (i, slot) in vals.iter_mut().enumerate().take(count) {
        let val = cx.heap.vm.registers[dst + i];
        *slot = val;
        if tree_mode && cx.heap.is_unique_value(val) {
            cx.heap.vm.registers[dst + i] = Value::UNDEFINED;
            if keep_unique {
                has_unique_child = true;
            } else {
                cx.heap.saturate_value_rc(val);
            }
        } else {
            cx.heap.saturate_value_rc(val);
        }
    }
    let site = unit.ic_base as usize + insn.c as usize;
    let cached_shape = if insn.c != FIELD_NO_SITE {
        let entry = cx.heap.ics.entry(site);
        entry.is_filled().then_some(ShapeId(entry.w0))
    } else {
        None
    };

    if let Some(id) = candidate.as_object()
        && let Some(target_shape) = cached_shape
    {
        let idx = id.index();
        let old_rc = cx.heap.objects.rc(idx);
        if crate::heap::arena::is_unique_rc(old_rc) {
            let header = *cx.heap.objects.get(idx);
            let needed_cap = crate::heap::values::class_len(count as u32);
            let cap_ok = header.shape == target_shape
                || (header.slots().len >= count as u32 && header.slots().len <= needed_cap.max(4));
            if header.kind == ObjectKind::Ordinary
                && header.flags == crate::heap::object::flags::EXTENSIBLE
                && header.elements().len == 0
                && cx.heap.shape(target_shape).width == count as u32
                && cap_ok
            {
                let slots = header.slots();
                if crate::heap::arena::has_unique_children_rc(old_rc) {
                    cx.heap.drop_perceus_slot_children(slots);
                    cx.heap.objects.set_unique_rc(idx);
                }
                if header.shape != target_shape {
                    cx.heap.objects.get_mut(idx).shape = target_shape;
                    cx.heap.values.slice_mut(slots)[count..].fill(Value::EMPTY);
                }
                for (i, &val) in vals[..count].iter().enumerate() {
                    cx.heap.values.set(slots, i as u32, val);
                }
                if !keep_unique {
                    cx.heap.objects.saturate_rc(idx);
                } else if has_unique_child {
                    cx.heap.objects.mark_unique_parent(idx);
                }
                cx.heap.ics.count_hit(IcKind::Literal);
                #[cfg(feature = "perceus-stats")]
                {
                    cx.heap.perceus_stats.reuse_object_hits += 1;
                }
                return Ok(Value::object(id));
            }
        }
    }

    // Miss path: drop `candidate` eagerly (if `rc == 1`, its header and slots
    // enter the free list before `alloc_object` runs!) and construct fresh.
    #[cfg(feature = "perceus-stats")]
    {
        cx.heap.perceus_stats.reuse_object_misses += 1;
    }
    cx.heap.drop_perceus_value(candidate);

    let mark = cx.heap.roots().mark();
    for &v in &vals[..count] {
        cx.heap.roots().push(v);
    }
    let prototype = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
    let object_res = cx
        .heap
        .alloc_object(ObjectKind::Ordinary, Some(prototype), count as u32)
        .map_err(|error| error::heap_error(cx, error));
    let object = match object_res {
        Ok(o) => o,
        Err(e) => {
            cx.heap.roots().truncate(mark);
            return Err(e);
        }
    };
    if keep_unique {
        cx.heap.objects.set_unique_rc(object.0);
        if has_unique_child {
            cx.heap.objects.mark_unique_parent(object.0);
        }
    }
    let entry = cx.heap.ics.entry(site);
    if insn.c != FIELD_NO_SITE
        && entry.is_filled()
        && cx.heap.shape(ShapeId(entry.w0)).width == count as u32
    {
        cx.heap.objects.get_mut(object.0).shape = ShapeId(entry.w0);
        let slots = cx.heap.objects.get(object.0).slots();
        for (i, &val) in vals[..count].iter().enumerate() {
            cx.heap.values.set(slots, i as u32, val);
        }
        cx.heap.ics.count_hit(IcKind::Literal);
    } else {
        cx.heap.roots().push(Value::object(object));
        let define_res = (|| -> Result<(), Throw> {
            for (i, &val) in vals[..count].iter().enumerate() {
                let key_val = cx
                    .heap
                    .bytecode_constant(frame.bytecode, pool_start + i as u32);
                let atom = key_val.as_string().expect("a literal key atom");
                property::define(cx, object, PropertyKey::atom(atom), val)?;
            }
            Ok(())
        })();
        if let Err(e) = define_res {
            cx.heap.roots().truncate(mark);
            return Err(e);
        }

        let final_shape = cx.heap.shape_of(object).index();
        let filled = insn.c != FIELD_NO_SITE
            && cx.heap.ics.record(
                site,
                IcEntry {
                    w0: final_shape,
                    w1: NONE,
                    w2: NONE,
                    w3: NONE,
                },
            );
        cx.heap.ics.count_miss(site, filled);
    }
    cx.heap.roots().truncate(mark);
    Ok(Value::object(object))
}

/// Clears the popped callee's overlapping register window so no `rc == 1`
/// return value aliases, borrowed parameters, or dead unique temporaries can
/// remain visible in the caller's register window.
#[inline(never)]
fn clear_popped_frame_window(cx: &mut Cx<'_>, done: &Frame) {
    let start = done.base as usize;
    let count = cx.unit(done.unit).register_count as usize;
    let reg_len = cx.heap.vm.registers.len();
    let end = start.saturating_add(count).min(reg_len);
    if start < end {
        cx.heap.vm.registers[start..end].fill(Value::UNDEFINED);
    }
}

/// Whether `shape_id` is a non-dictionary transition shape rooted at
/// `(%Object.prototype%, Ordinary)` whose properties are all plain
/// `PropertyFlags::DEFAULT` data properties (writable, enumerable,
/// configurable, non-accessor, non-autoinit).
#[inline]
fn is_pure_object_data_shape(heap: &Heap, obj_proto: ObjectId, shape_id: ShapeId) -> bool {
    let shape = heap.shape(shape_id);
    if shape.is_dictionary()
        || shape.kind != ObjectKind::Ordinary
        || shape.prototype != Some(obj_proto)
    {
        return false;
    }
    let mut cur = shape;
    while cur.count > 0 {
        if cur.flags != PropertyFlags::DEFAULT {
            return false;
        }
        cur = heap.shape(cur.parent.expect("non-root shape has a parent"));
    }
    true
}

/// Whether `value` is eligible for zero-allocation in-place spread delta reuse
/// (`Opcode::IsUniqueSpread`): `rc == 1`, ordinary, extensible, no dense
/// elements, and a pure-data `%Object.prototype%` transition shape.
#[inline(never)]
pub(super) fn is_unique_spread_value(cx: &Cx<'_>, value: Value) -> bool {
    is_unique_spread(cx, value)
}

#[inline(never)]
fn is_unique_spread(cx: &Cx<'_>, value: Value) -> bool {
    if let Some(sid) = value.as_struct() {
        return crate::heap::arena::is_unique_rc(cx.heap.packed.rc(sid))
            && !cx.heap.packed.slab(sid.schema()).is_inflated(sid.slot());
    }
    let Some(id) = value.as_object() else {
        return false;
    };
    let idx = id.index();
    if !crate::heap::arena::is_unique_rc(cx.heap.objects.rc(idx)) {
        return false;
    }
    let header = *cx.heap.objects.get(idx);
    if header.kind != ObjectKind::Ordinary
        || header.flags != crate::heap::object::flags::EXTENSIBLE
        || header.elements().len != 0
    {
        return false;
    }
    let obj_proto = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
    is_pure_object_data_shape(cx.heap, obj_proto, header.shape)
}

/// Perceus spread delta update (`Opcode::ReuseSpreadLit`): consumes candidate
/// `b` (`b = undefined`) and applies `count = imm >> 24` override field values
/// at `a .. a + count` (keys at constant pool `imm & REUSE_POOL_MASK`).
/// Supports both `PackedStruct` (`0xFFFF`, in-place overwrite when unique or
/// `memcpy` clone when shared) and `Ordinary` objects, preserving linear unique
/// children when `REUSE_TREE_FLAG` is set.
#[inline(never)]
fn reuse_spread_literal(
    cx: &mut Cx<'_>,
    frame: &Frame,
    unit: &CodeUnit,
    insn: Insn,
) -> Result<Value, Throw> {
    let count = (insn.imm >> 24) as usize;
    let tree_mode = (insn.imm & crate::bytecode::REUSE_TREE_FLAG) != 0;
    let pool_start = insn.imm & crate::bytecode::REUSE_POOL_MASK;
    let base = frame.base as usize;
    let dst = base + insn.a as usize;
    let cand_reg = base + insn.b as usize;
    let candidate = cx.heap.vm.registers[cand_reg];
    cx.heap.vm.registers[cand_reg] = Value::UNDEFINED;

    let keep_unique =
        !unit.has(flags::PERCEUS_UNIQUE) || frame.flags & frame_flags::PERCEUS_CALL != 0;

    let mut vals = [Value::UNDEFINED; crate::bytecode::MAX_REUSE_FIELDS];
    let mut has_unique_child = false;
    for (i, slot) in vals.iter_mut().enumerate().take(count) {
        let val = cx.heap.vm.registers[dst + i];
        *slot = val;
        if tree_mode && cx.heap.is_unique_value(val) {
            cx.heap.vm.registers[dst + i] = Value::UNDEFINED;
            if keep_unique {
                has_unique_child = true;
            } else {
                cx.heap.saturate_value_rc(val);
            }
        } else {
            cx.heap.saturate_value_rc(val);
        }
    }

    // Fast path for clean `PackedStruct` candidates (both unique in-place reuse
    // and shared `memcpy` clone inside the same `PackedSlab`).
    if let Some(sid) = candidate.as_struct()
        && !cx.heap.packed.slab(sid.schema()).is_inflated(sid.slot())
    {
        let schema = sid.schema();
        let mut field_indices = [0usize; crate::bytecode::MAX_REUSE_FIELDS];
        let mut all_compatible = true;
        for i in 0..count {
            let key_val = cx
                .heap
                .bytecode_constant(frame.bytecode, pool_start + i as u32);
            let atom = key_val.as_string().expect("a spread key atom");
            let slab = cx.heap.packed.slab(schema);
            if let Some(idx) = slab.lookup_key(atom)
                && slab.field_type(idx).matches(vals[i])
            {
                field_indices[i] = idx;
            } else {
                all_compatible = false;
                break;
            }
        }
        if all_compatible {
            let is_uniq = crate::heap::arena::is_unique_rc(cx.heap.packed.rc(sid));
            if is_uniq {
                let slot = sid.slot();
                for i in 0..count {
                    let fidx = field_indices[i];
                    let old = cx.heap.packed.slab(schema).get_field(slot, fidx);
                    cx.heap
                        .packed
                        .slab_mut(schema)
                        .set_field(slot, fidx, vals[i]);
                    if cx.heap.is_unique_value(old) {
                        cx.heap.drop_perceus_value(old);
                    }
                }
                if !keep_unique {
                    cx.heap.packed.saturate_rc(sid);
                } else if has_unique_child {
                    cx.heap.packed.mark_unique_parent(sid);
                }
                #[cfg(feature = "perceus-stats")]
                {
                    cx.heap.perceus_stats.reuse_spread_hits += 1;
                }
                return Ok(Value::packed_struct(sid));
            }
            // Shared `PackedStruct`: allocate a fresh slot in the same slab and `memcpy`!
            let initial_rc = if !keep_unique {
                crate::heap::arena::RC_SATURATED
            } else if has_unique_child {
                crate::heap::arena::RC_UNIQUE_PARENT
            } else {
                crate::heap::arena::RC_UNIQUE_LEAF
            };
            let mut keep_vals = [Value::UNDEFINED; crate::bytecode::MAX_REUSE_FIELDS + 1];
            keep_vals[0] = candidate;
            keep_vals[1..1 + count].copy_from_slice(&vals[..count]);
            if let Some(new_sid) = cx
                .heap
                .alloc_packed_struct(schema, initial_rc, &keep_vals[..1 + count])
                .map_err(|error| error::heap_error(cx, error))?
            {
                let slab = cx.heap.packed.slab_mut(schema);
                slab.clone_slot_bytes(new_sid.slot(), sid.slot());
                for i in 0..count {
                    slab.set_field(new_sid.slot(), field_indices[i], vals[i]);
                }
                return Ok(Value::packed_struct(new_sid));
            }
        }
    }

    if is_unique_spread(cx, candidate)
        && let Some(id) = candidate.as_object()
    {
        let mut cur_shape = cx.heap.shape_of(id);
        let mark = cx.heap.roots().mark();
        let mut rooted = false;
        let apply = (|| -> Result<(), Throw> {
            for (i, &val) in vals[..count].iter().enumerate() {
                let key_val = cx
                    .heap
                    .bytecode_constant(frame.bytecode, pool_start + i as u32);
                let atom = key_val.as_string().expect("a spread key atom");
                let key = PropertyKey::atom(atom);
                if let Some((slot, flags)) = cx.heap.shape_lookup(cur_shape, key)
                    && flags == PropertyFlags::DEFAULT
                {
                    let old = cx.heap.get_slot(id, slot);
                    cx.heap.set_slot(id, slot, val);
                    if cx.heap.is_unique_value(old) {
                        cx.heap.drop_perceus_value(old);
                    }
                } else {
                    if !rooted {
                        cx.heap.roots().push(Value::object(id));
                        for &v in &vals[i..count] {
                            cx.heap.roots().push(v);
                        }
                        rooted = true;
                    }
                    property::define(cx, id, key, val)?;
                    cur_shape = cx.heap.shape_of(id);
                }
            }
            Ok(())
        })();
        cx.heap.roots().truncate(mark);
        apply?;
        if !keep_unique {
            cx.heap.objects.saturate_rc(id.index());
        } else if has_unique_child {
            cx.heap.objects.mark_unique_parent(id.index());
        }
        #[cfg(feature = "perceus-stats")]
        {
            cx.heap.perceus_stats.reuse_spread_hits += 1;
        }
        return Ok(Value::object(id));
    }

    // Fallback path: preserve ECMA-262 CopyDataProperties + DefineField semantics.
    #[cfg(feature = "perceus-stats")]
    {
        cx.heap.perceus_stats.reuse_spread_misses += 1;
    }
    if cx.heap.is_unique_parent_value(candidate) {
        cx.heap.saturate_value_rc(candidate);
    }
    let mark = cx.heap.roots().mark();
    cx.heap.roots().push(candidate);
    for &v in &vals[..count] {
        cx.heap.roots().push(v);
    }
    let result = (|| -> Result<ObjectId, Throw> {
        let prototype = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
        let object = cx
            .heap
            .alloc_object(ObjectKind::Ordinary, Some(prototype), (count as u32).max(4))
            .map_err(|error| error::heap_error(cx, error))?;
        cx.heap.roots().push(Value::object(object));
        super::object::copy_data_properties(cx, object, candidate, &[])?;
        if keep_unique {
            cx.heap.objects.set_unique_rc(object.0);
            if has_unique_child {
                cx.heap.objects.mark_unique_parent(object.0);
            }
        }
        for (i, &val) in vals[..count].iter().enumerate() {
            let key_val = cx
                .heap
                .bytecode_constant(frame.bytecode, pool_start + i as u32);
            let atom = key_val.as_string().expect("a spread key atom");
            property::define(cx, object, PropertyKey::atom(atom), val)?;
        }
        Ok(object)
    })();
    cx.heap.roots().truncate(mark);
    let object = result?;
    cx.heap.drop_perceus_value(candidate);
    Ok(Value::object(object))
}

/// How two numbers compare, as one of the [`LESS`], [`EQUAL`], [`GREATER`]
/// and [`UNORDERED`] bits; `None` unless both are numbers.
#[cfg_attr(not(debug_assertions), inline(always))]
fn order(x: Value, y: Value) -> Option<u8> {
    if let (Some(i), Some(j)) = (x.as_int32(), y.as_int32()) {
        return Some(match i.cmp(&j) {
            Ordering::Less => LESS,
            Ordering::Equal => EQUAL,
            Ordering::Greater => GREATER,
        });
    }
    let (f, g) = (x.as_f64()?, y.as_f64()?);
    Some(match f.partial_cmp(&g) {
        Some(Ordering::Less) => LESS,
        Some(Ordering::Equal) => EQUAL,
        Some(Ordering::Greater) => GREATER,
        None => UNORDERED,
    })
}

const LESS: u8 = 1 << 0;
const EQUAL: u8 = 1 << 1;
const GREATER: u8 = 1 << 2;
const UNORDERED: u8 = 1 << 3;
/// A compare-jump's right operand is the `i16` literal.
const IMMEDIATE: u8 = 1 << 4;

/// Per opcode, the orders of two numbers for which a compare-jump is taken or
/// a comparison is true (`==` and `===` agree on numbers), and
/// [`IMMEDIATE`]. Zero for every other opcode.
static JUMP_MASKS: [u8; 256] = {
    let mut masks = [0u8; 256];
    let mut index = 0;
    while index < Opcode::ALL.len() {
        let op = Opcode::ALL[index];
        let unordered_not = LESS | EQUAL | GREATER | UNORDERED;
        let mask = match op {
            Opcode::JLt | Opcode::JLtI | Opcode::Lt => LESS,
            Opcode::JLte | Opcode::JLteI | Opcode::Lte => LESS | EQUAL,
            Opcode::JGt | Opcode::JGtI | Opcode::Gt => GREATER,
            Opcode::JGte | Opcode::JGteI | Opcode::Gte => GREATER | EQUAL,
            Opcode::JNlt | Opcode::JNltI => unordered_not & !LESS,
            Opcode::JNlte | Opcode::JNlteI => unordered_not & !(LESS | EQUAL),
            Opcode::JNgt | Opcode::JNgtI => unordered_not & !GREATER,
            Opcode::JNgte | Opcode::JNgteI => unordered_not & !(GREATER | EQUAL),
            Opcode::JEq
            | Opcode::JEqI
            | Opcode::Eq
            | Opcode::JStrictEq
            | Opcode::JStrictEqI
            | Opcode::StrictEq => EQUAL,
            Opcode::JNeq
            | Opcode::JNeqI
            | Opcode::Neq
            | Opcode::JStrictNeq
            | Opcode::JStrictNeqI
            | Opcode::StrictNeq => unordered_not & !EQUAL,
            _ => 0,
        };
        let immediate = match op.format() {
            crate::bytecode::Format::AShortJump => IMMEDIATE,
            _ => 0,
        };
        masks[op as usize] = mask | immediate;
        index += 1;
    }
    masks
};

/// A comparison the loop evaluates: a relation, `==` or `===`.
#[derive(Clone, Copy)]
enum Test {
    Relation(Relation),
    Loose,
    Strict,
}

impl Test {
    /// `==` and `===` decided from the bits, before the general algorithms: the
    /// same value that is not a double (`NaN` is not equal to itself), and
    /// `null` or `undefined` against anything (measured on Richards'
    /// `x == null` tests). `None` for the rest.
    #[inline(always)]
    fn quick(self, heap: &Heap, x: Value, y: Value) -> Option<bool> {
        // Kept out of the comparison arms (it is called from `slow`), whose
        // size the hot numeric loops are sensitive to.
        if matches!(self, Test::Relation(_)) {
            return None;
        }
        if x == y && !x.is_double() {
            return Some(true);
        }
        let nullish = |value: Value| value.is_undefined() || value.is_null();
        match self {
            // Against `null` or `undefined`, an object is equal only if it
            // is `IsHTMLDDA`.
            Test::Loose if nullish(x) || nullish(y) => Some(
                (nullish(x) || ops::is_html_dda(heap, x))
                    && (nullish(y) || ops::is_html_dda(heap, y)),
            ),
            Test::Loose if nullish(x) && nullish(y) => Some(true),
            // Different bits: equal only between numbers, strings or
            // BigInts of equal value.
            Test::Strict
                if nullish(x)
                    || nullish(y)
                    || x.as_bool().is_some()
                    || y.as_bool().is_some()
                    || x.is_any_object()
                    || y.is_any_object() =>
            {
                Some(false)
            }
            _ => None,
        }
    }

    #[inline(never)]
    fn slow(self, cx: &mut Cx<'_>, x: Value, y: Value) -> Result<bool, Throw> {
        if let Some(holds) = self.quick(cx.heap, x, y) {
            return Ok(holds);
        }
        match self {
            Test::Relation(relation) => ops::relation(cx, relation, x, y),
            Test::Loose => ops::loose_eq(cx, x, y),
            Test::Strict => Ok(ops::strict_eq(cx.heap, x, y)),
        }
    }
}

/// A value comparison's test and the result that makes it true, for the
/// slow path.
fn test_of(op: Opcode) -> (Test, bool) {
    match op {
        Opcode::Lt => (Test::Relation(Relation::Lt), true),
        Opcode::Lte => (Test::Relation(Relation::Lte), true),
        Opcode::Gt => (Test::Relation(Relation::Gt), true),
        Opcode::Gte => (Test::Relation(Relation::Gte), true),
        Opcode::Eq => (Test::Loose, true),
        Opcode::Neq => (Test::Loose, false),
        Opcode::StrictEq => (Test::Strict, true),
        _ => (Test::Strict, false),
    }
}

/// A compare-jump's test and the result that takes it, for the slow path.
fn jump_of(op: Opcode) -> (Test, bool) {
    use Relation as R;
    use Test as T;
    match op {
        Opcode::JLt => (T::Relation(R::Lt), true),
        Opcode::JLte => (T::Relation(R::Lte), true),
        Opcode::JGt => (T::Relation(R::Gt), true),
        Opcode::JGte => (T::Relation(R::Gte), true),
        Opcode::JNlt => (T::Relation(R::Lt), false),
        Opcode::JNlte => (T::Relation(R::Lte), false),
        Opcode::JNgt => (T::Relation(R::Gt), false),
        Opcode::JNgte => (T::Relation(R::Gte), false),
        Opcode::JEq => (T::Loose, true),
        Opcode::JNeq => (T::Loose, false),
        Opcode::JStrictEq => (T::Strict, true),
        Opcode::JStrictNeq => (T::Strict, false),
        Opcode::JLtI => (T::Relation(R::Lt), true),
        Opcode::JLteI => (T::Relation(R::Lte), true),
        Opcode::JGtI => (T::Relation(R::Gt), true),
        Opcode::JGteI => (T::Relation(R::Gte), true),
        Opcode::JNltI => (T::Relation(R::Lt), false),
        Opcode::JNlteI => (T::Relation(R::Lte), false),
        Opcode::JNgtI => (T::Relation(R::Gt), false),
        Opcode::JNgteI => (T::Relation(R::Gte), false),
        Opcode::JEqI => (T::Loose, true),
        Opcode::JNeqI => (T::Loose, false),
        Opcode::JStrictEqI => (T::Strict, true),
        _ => (T::Strict, false),
    }
}

/// `x op y` for two numbers; `None` sends the operation to the slow path.
#[inline]
fn arith_fast(op: Arith, x: Value, y: Value) -> Option<Value> {
    if let (Some(i), Some(j)) = (x.as_int32(), y.as_int32()) {
        let shift = j as u32 & 31;
        let value = match op {
            Arith::Mul => mul_int(i, j),
            Arith::Mod => mod_int(i, j),
            Arith::Shl => Some(Value::int32(i.wrapping_shl(shift))),
            Arith::Sar => Some(Value::int32(i >> shift)),
            Arith::Shr => i32::try_from((i as u32) >> shift).ok().map(Value::int32),
            Arith::BitAnd => Some(Value::int32(i & j)),
            Arith::BitOr => Some(Value::int32(i | j)),
            Arith::BitXor => Some(Value::int32(i ^ j)),
            Arith::Add | Arith::Sub | Arith::Div | Arith::Pow => None,
        };
        if value.is_some() {
            return value;
        }
    }
    if matches!(op, Arith::Mul | Arith::Div) && x.is_number() && y.is_number() {
        let (f, g) = (x.as_f64()?, y.as_f64()?);
        // The double forms of the hottest operators stay in the arm. A
        // product stays a double, as a sum does; a quotient becomes an
        // `Int32` when it is one, since it is often an index.
        return Some(match op {
            Arith::Mul => Value::number(f * g),
            Arith::Div => divide_numbers(f, g),
            _ => unreachable!("a product or quotient"),
        });
    }
    None
}

// Quotient normalization has several conversion checks. Keep that sequence
// behind one call rather than expanding it into the dispatch loop.
#[inline(never)]
fn divide_numbers(x: f64, y: f64) -> Value {
    number::number(x / y)
}

/// Decode the operation only after the specialized numeric path misses.
/// Sharing this continuation keeps conversions and exceptions out of the
/// hot arms, without duplicating their call/throw machinery per operator.
#[inline(never)]
fn arith_slow(cx: &mut Cx<'_>, op: Opcode, x: Value, y: Value) -> Result<Value, Throw> {
    let op = match op {
        Opcode::Mul | Opcode::MulI => Arith::Mul,
        Opcode::Div => Arith::Div,
        Opcode::Mod => Arith::Mod,
        Opcode::Pow => Arith::Pow,
        Opcode::Shl | Opcode::ShlI => Arith::Shl,
        Opcode::Sar | Opcode::SarI => Arith::Sar,
        Opcode::Shr | Opcode::ShrI => Arith::Shr,
        Opcode::BitAnd | Opcode::BitAndI => Arith::BitAnd,
        Opcode::BitOr | Opcode::BitOrI => Arith::BitOr,
        Opcode::BitXor | Opcode::BitXorI => Arith::BitXor,
        _ => unreachable!("an arithmetic opcode"),
    };
    ops::arith(cx, op, x, y)
}

/// `Neg`, `Plus`, `ToNumeric` and `BitNot` on numbers.
#[cfg_attr(not(debug_assertions), inline(always))]
fn unary_fast(op: Opcode, x: Value) -> Option<Value> {
    if let Some(i) = x.as_int32() {
        return match op {
            Opcode::Neg if i != 0 && i != i32::MIN => Some(Value::int32(-i)),
            Opcode::Neg => None,
            Opcode::BitNot => Some(Value::int32(!i)),
            _ => Some(x),
        };
    }
    match op {
        Opcode::Plus | Opcode::ToNumeric if x.is_number() => Some(x),
        Opcode::Neg if x.is_double() => Some(number::number(-x.as_f64()?)),
        _ => None,
    }
}

#[cfg(feature = "f32")]
#[cfg_attr(not(debug_assertions), inline(always))]
fn f32_from_reg(x: Value) -> f32 {
    f32::from_bits(x.bits() as u32)
}

#[cfg(feature = "f32")]
#[cfg_attr(not(debug_assertions), inline(always))]
fn reg_from_f32(f: f32) -> Value {
    Value::int32(f.to_bits() as i32)
}

#[cfg(feature = "f32")]
#[cfg_attr(not(debug_assertions), inline(always))]
fn fast_to_f32(x: Value) -> Option<Value> {
    if let Some(i) = x.as_int32() {
        return Some(reg_from_f32(i as f32));
    }
    if x.is_double() {
        return Some(reg_from_f32(f64::from_bits(x.bits()) as f32));
    }
    None
}

#[cfg(feature = "f32")]
#[cfg_attr(not(debug_assertions), inline(always))]
fn fast_get_f32_elem(
    objects: &crate::heap::arena::Arena<crate::heap::object::ObjectHeader>,
    internals: &crate::heap::arena::Arena<crate::heap::object::Internal>,
    buffer_epoch: u32,
    object: Value,
    key: Value,
) -> Option<Value> {
    let (Some(target), Some(index)) = (object.as_object(), key.as_int32()) else {
        return None;
    };
    if index < 0 {
        return None;
    }
    let header = objects.get(target.index());
    if header.kind != ObjectKind::TypedArray {
        return None;
    }
    typed::fast_get_f32_bits(internals, header.payload, buffer_epoch, index as u32)
}

#[cfg(feature = "f32")]
#[cfg_attr(not(debug_assertions), inline(always))]
fn fast_set_f32_elem(
    objects: &crate::heap::arena::Arena<crate::heap::object::ObjectHeader>,
    internals: &mut crate::heap::arena::Arena<crate::heap::object::Internal>,
    buffer_epoch: u32,
    object: Value,
    key: Value,
    value: Value,
) -> bool {
    let (Some(target), Some(index)) = (object.as_object(), key.as_int32()) else {
        return false;
    };
    if index < 0 {
        return false;
    }
    let header = objects.get(target.index());
    if header.kind != ObjectKind::TypedArray {
        return false;
    }
    typed::fast_set_f32_bits(
        internals,
        header.payload,
        buffer_epoch,
        index as u32,
        value.bits() as u32,
    )
}

#[cfg(feature = "f32")]
#[inline(never)]
fn slow_f32_op(cx: &mut Cx<'_>, unit: &CodeUnit, insn: Insn) -> Result<(), Throw> {
    let base = top_frame(&cx.heap.vm.frames).base as usize;
    match insn.op {
        Opcode::F32Unary => {
            debug_assert_eq!(insn.int(), crate::bytecode::f32_unary::TO_F32);
            let x = cx.heap.vm.registers[base + insn.b as usize];
            let v = to_f32_slow(cx, x)?;
            cx.heap.vm.registers[base + insn.a as usize] = v;
            Ok(())
        }
        Opcode::GetF32Elem => {
            let object = cx.heap.vm.registers[base + insn.b as usize];
            let key = cx.heap.vm.registers[base + insn.c as usize];
            let v = get_f32_elem_slow(cx, object, key)?;
            cx.heap.vm.registers[base + insn.a as usize] = v;
            Ok(())
        }
        Opcode::SetF32Elem => {
            let object = cx.heap.vm.registers[base + insn.a as usize];
            let key = cx.heap.vm.registers[base + insn.b as usize];
            let raw_bits = cx.heap.vm.registers[base + insn.c as usize].bits() as u32;
            set_f32_elem_slow(cx, object, key, raw_bits, unit.has(flags::STRICT))
        }
        _ => unreachable!("slow_f32_op"),
    }
}

#[cfg(feature = "f32")]
#[cfg_attr(not(debug_assertions), inline(always))]
fn order_f32(x: Value, y: Value) -> u8 {
    let (a, b) = (f32_from_reg(x), f32_from_reg(y));
    match a.partial_cmp(&b) {
        Some(Ordering::Less) => LESS,
        Some(Ordering::Equal) => EQUAL,
        Some(Ordering::Greater) => GREATER,
        None => UNORDERED,
    }
}

#[cfg(feature = "f32")]
#[inline]
fn box_f32(f: f32) -> Value {
    crate::float::value_from_f32(f)
}

#[cfg(feature = "f32")]
#[inline(never)]
fn to_f32_slow(cx: &mut Cx<'_>, x: Value) -> Result<Value, Throw> {
    ops::to_number(cx, x).map(|n| reg_from_f32(n as f32))
}

#[cfg(feature = "f32")]
#[inline(never)]
fn math_f32_unary(op: i32, x: Value) -> Value {
    use crate::bytecode::f32_unary;
    let fx = f32_from_reg(x);
    let out = match op {
        f32_unary::ABS => fx.abs(),
        f32_unary::FLOOR => crate::float::floorf(fx),
        f32_unary::CEIL => crate::float::ceilf(fx),
        f32_unary::ROUND => crate::float::round_half_up_f32(fx),
        f32_unary::TRUNC => crate::float::truncf(fx),
        f32_unary::SIN => crate::float::sinf(fx),
        f32_unary::COS => crate::float::cosf(fx),
        _ => f32::NAN,
    };
    reg_from_f32(out)
}

#[cfg(feature = "f32")]
#[inline(never)]
fn math_f32_binary(op: i32, x: Value, y: Value) -> Value {
    use crate::bytecode::f32_binary;
    let (fx, fy) = (f32_from_reg(x), f32_from_reg(y));
    let out = match op {
        f32_binary::MIN => crate::float::min_f32(fx, fy),
        f32_binary::MAX => crate::float::max_f32(fx, fy),
        f32_binary::ATAN2 => crate::float::atan2f(fx, fy),
        _ => f32::NAN,
    };
    reg_from_f32(out)
}

#[cfg(feature = "f32")]
#[inline(never)]
fn get_f32_elem_slow(cx: &mut Cx<'_>, object: Value, key: Value) -> Result<Value, Throw> {
    let elem = property::get_computed(cx, object, key)?;
    if let Some(i) = elem.as_int32() {
        return Ok(reg_from_f32(i as f32));
    }
    if elem.is_double() {
        return Ok(reg_from_f32(f64::from_bits(elem.bits()) as f32));
    }
    cx.heap.saturate_value_rc(elem);
    to_f32_slow(cx, elem)
}

#[cfg(feature = "f32")]
#[inline(never)]
fn set_f32_elem_slow(
    cx: &mut Cx<'_>,
    object: Value,
    key: Value,
    raw_bits: u32,
    strict: bool,
) -> Result<(), Throw> {
    let val = crate::float::value_from_f32(f32::from_bits(raw_bits));
    ops::to_property_key(cx, key).and_then(|k| property::set(cx, object, k, val, strict))
}

/// The completion to install after the dispatch loop restores its caller.
/// No allocation may occur between popping the callee and rooting this value.
struct Resume {
    pc: u32,
    dst: u32,
    value: Value,
}

enum Returned {
    /// The entry frame returned this value.
    Exit(Value),
    /// The caller is on top; restore its roots before installing the value.
    Resume(Resume),
}

/// The suspension opcodes. Each saves the running frame into its activation
/// record and leaves it: `InitialYield` returns the new generator to the
/// caller, `AsyncStart` runs the body and returns the promise, `Yield`,
/// `YieldStar` and `Await` leave the nested loop of the resumption (their frame
/// is its entry frame).
#[inline(never)]
fn suspend_op(cx: &mut Cx<'_>, unit: &CodeUnit, insn: Insn, pc: usize) -> Result<Returned, Throw> {
    use super::suspend;
    use crate::heap::object::InternalTag;
    let frame_copy = top_frame(&cx.heap.vm.frames);
    let frame = &frame_copy;
    match insn.op {
        Opcode::InitialYield => {
            let asynchronous = unit.has(flags::ASYNC);
            let prototype = suspend::generator_prototype(cx, frame.function, asynchronous)?;
            let (tag, aux) = if asynchronous {
                (InternalTag::AsyncGenerator, Value::UNDEFINED)
            } else {
                (InternalTag::Generator, Value::UNDEFINED)
            };
            let record = suspend::new_record(cx, tag, prototype, frame.function, aux)?;
            suspend::save_frame(cx, frame, unit, pc as u32, record, suspend::START);
            Ok(finish_return(cx, Value::object(record)))
        }
        Opcode::AsyncStart => {
            let prototype = cx.ensure_intrinsic_throw(Intrinsic::PromisePrototype)?;
            let promise = super::jobs::new_promise(cx, prototype)?;
            cx.heap.roots().push(Value::object(promise));
            let object_prototype = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
            let record = suspend::new_record(
                cx,
                InternalTag::AsyncFunction,
                object_prototype,
                frame.function,
                Value::object(promise),
            );
            cx.heap.roots().pop_one();
            let record = record?;
            suspend::save_frame(cx, frame, unit, pc as u32, record, suspend::START);
            let done = cx.heap.vm.pop_frame().expect("the async frame");
            cx.heap.vm.top = done.base;
            // The body runs on a frame entered from here: the backtrace
            // places the caller at its call.
            let entered = done.flags & frame_flags::ENTRY == 0 && done.return_pc > 0;
            if entered {
                cx.heap.vm.natives.push(super::NativeSite {
                    depth: cx.heap.vm.frames.len() as u32,
                    pc: done.return_pc - 1,
                    callee: Value::UNDEFINED,
                });
            }
            let promise = suspend::start_async(cx, record);
            if entered {
                cx.heap.vm.natives.pop();
            }
            let promise = promise?;
            if done.flags & frame_flags::ENTRY != 0 {
                return Ok(Returned::Exit(promise));
            }
            Ok(Returned::Resume(Resume {
                pc: done.return_pc,
                dst: done.return_dst,
                value: promise,
            }))
        }
        Opcode::Yield | Opcode::YieldStar => {
            let Some(&record) = cx.heap.vm.active.last() else {
                return Err(invalid_bytecode_operand(
                    cx,
                    "yield outside active generator",
                ));
            };
            let value = cx.heap.vm.registers[frame.base as usize + insn.a as usize];
            suspend::save_frame(cx, frame, unit, pc as u32, record, suspend::YIELD);
            Ok(finish_return(cx, value))
        }
        _ => {
            let value = cx.heap.vm.registers[frame.base as usize + insn.a as usize];
            suspend::await_value(cx, value)?;
            let Some(&record) = cx.heap.vm.active.last() else {
                return Err(invalid_bytecode_operand(
                    cx,
                    "await outside active async frame",
                ));
            };
            suspend::save_frame(cx, frame, unit, pc as u32, record, suspend::AWAIT);
            Ok(finish_return(cx, Value::UNDEFINED))
        }
    }
}

/// Pops the returning frame (and the frames a tail call returns through),
/// applies a constructor's receiver rule and hands the caller's completion
/// to the dispatch loop, which restores the root range before writing it.
#[inline]
fn finish_return(cx: &mut Cx<'_>, value: Value) -> Returned {
    let done = cx.heap.vm.pop_frame().expect("a frame");
    finish_popped_return(cx, done, value)
}

/// A return already detached by the loop; uncommon receiver and tail rules
/// consume it without looking up or popping the same frame again.
#[inline(never)]
fn finish_popped_return(cx: &mut Cx<'_>, mut done: Frame, mut value: Value) -> Returned {
    loop {
        if done.flags & frame_flags::PERCEUS_CALL != 0 {
            let slot = done.base as usize + 1;
            if slot < cx.heap.vm.registers.len() {
                let leftover = cx.heap.vm.registers[slot];
                cx.heap.vm.registers[slot] = Value::UNDEFINED;
                if leftover != value {
                    cx.heap.drop_perceus_value(leftover);
                }
            }
        } else if done.flags & frame_flags::CONSTRUCT == 0 && cx.heap.has_unique() {
            cx.heap.saturate_value_rc(value);
        }
        if done.flags & frame_flags::CONSTRUCT != 0 {
            learn_receiver_size(cx, &done);
            if !value.is_any_object() {
                value = cx.heap.vm.registers[done.base as usize];
            } else if cx.heap.objects.has_unique() {
                let this = cx.heap.vm.registers[done.base as usize];
                if this != value {
                    cx.heap.drop_perceus_value(this);
                }
            }
        }
        if (done.flags & (frame_flags::PERCEUS_CALL | frame_flags::PERCEUS_BORROW) != 0)
            || cx.heap.has_unique()
        {
            clear_popped_frame_window(cx, &done);
        }
        if done.flags & frame_flags::ENTRY != 0 {
            return Returned::Exit(value);
        }
        if done.flags & frame_flags::TAIL != 0 {
            done = cx.heap.vm.pop_frame().expect("a tail caller");
            continue;
        }
        return Returned::Resume(Resume {
            pc: done.return_pc,
            dst: done.return_dst,
            value,
        });
    }
}

/// `i * j` unless it overflows or is `-0`.
#[inline]
fn mul_int(i: i32, j: i32) -> Option<Value> {
    let product = i.checked_mul(j)?;
    if product == 0 && (i < 0 || j < 0) {
        return None;
    }
    Some(Value::int32(product))
}

/// `i % j` for a non-negative dividend and positive divisor.
#[inline]
fn mod_int(i: i32, j: i32) -> Option<Value> {
    if i >= 0 && j > 0 {
        Some(Value::int32(i % j))
    } else {
        None
    }
}
