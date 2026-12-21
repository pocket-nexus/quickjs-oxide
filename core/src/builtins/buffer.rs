//! `ArrayBuffer`, `SharedArrayBuffer` and `DataView`. A buffer is an internal
//! record (tags `ArrayBuffer`, `SharedArrayBuffer`) holding a [`Buffer`]; a
//! `DataView` (tag `DataView`) holds the buffer in slot 0 and a byte [`View`].
//! `Symbol.species` is not consulted: `slice` makes an intrinsic buffer.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::bigint::to_index;
use super::{
    Native, accessor, getter, install_constructor, link_constructor, methods, to_string_tag,
};
use crate::heap::HeapError;
use crate::heap::buffer::{Buffer, ElementKind, MAX_BUFFER_LENGTH, Store, View};
use crate::heap::object::{InternalData, InternalTag, ObjectKind};
use crate::runtime::{Intrinsic, WellKnown};
use crate::value::{ObjectId, Value};
use crate::vm::native::CallSite;
use crate::vm::object as internal;
use crate::vm::{Cx, Throw, error, ops, typed};

pub(super) fn install(cx: &mut Cx<'_>) -> Result<(), HeapError> {
    let object_prototype = cx.realm.intrinsic(Intrinsic::ObjectPrototype);
    let species = WellKnown::key(cx.realm.symbols.species);

    let prototype = super::plain_object(cx, Some(object_prototype), 12)?;
    cx.set_intrinsic(Intrinsic::ArrayBufferPrototype, prototype);
    let constructor = install_constructor(cx, Native::ArrayBufferConstructor)?;
    cx.set_intrinsic(Intrinsic::ArrayBuffer, constructor);
    methods(cx, constructor, &[Native::ArrayBufferIsView])?;
    accessor(
        cx,
        constructor,
        species,
        "[Symbol.species]",
        Some(Native::SpeciesGetter),
        None,
    )?;
    getter(cx, prototype, "byteLength", Native::ArrayBufferByteLength)?;
    getter(
        cx,
        prototype,
        "maxByteLength",
        Native::ArrayBufferMaxByteLength,
    )?;
    getter(cx, prototype, "resizable", Native::ArrayBufferResizable)?;
    getter(cx, prototype, "detached", Native::ArrayBufferDetached)?;
    methods(
        cx,
        prototype,
        &[
            Native::ArrayBufferResize,
            Native::ArrayBufferSlice,
            Native::ArrayBufferTransfer,
            Native::ArrayBufferTransferToFixedLength,
        ],
    )?;
    to_string_tag(cx, prototype, "ArrayBuffer")?;
    link_constructor(cx, constructor, prototype)?;

    let prototype = super::plain_object(cx, Some(object_prototype), 8)?;
    cx.set_intrinsic(Intrinsic::SharedArrayBufferPrototype, prototype);
    let constructor = install_constructor(cx, Native::SharedArrayBufferConstructor)?;
    accessor(
        cx,
        constructor,
        species,
        "[Symbol.species]",
        Some(Native::SpeciesGetter),
        None,
    )?;
    getter(
        cx,
        prototype,
        "byteLength",
        Native::SharedArrayBufferByteLength,
    )?;
    getter(
        cx,
        prototype,
        "maxByteLength",
        Native::SharedArrayBufferMaxByteLength,
    )?;
    getter(cx, prototype, "growable", Native::SharedArrayBufferGrowable)?;
    methods(
        cx,
        prototype,
        &[
            Native::SharedArrayBufferGrow,
            Native::SharedArrayBufferSlice,
        ],
    )?;
    to_string_tag(cx, prototype, "SharedArrayBuffer")?;
    link_constructor(cx, constructor, prototype)?;

    let prototype = super::plain_object(cx, Some(object_prototype), 28)?;
    cx.set_intrinsic(Intrinsic::DataViewPrototype, prototype);
    let constructor = install_constructor(cx, Native::DataViewConstructor)?;
    getter(cx, prototype, "buffer", Native::DataViewBuffer)?;
    getter(cx, prototype, "byteLength", Native::DataViewByteLength)?;
    getter(cx, prototype, "byteOffset", Native::DataViewByteOffset)?;
    methods(
        cx,
        prototype,
        &[
            Native::DataViewGetInt8,
            Native::DataViewGetUint8,
            Native::DataViewGetInt16,
            Native::DataViewGetUint16,
            Native::DataViewGetInt32,
            Native::DataViewGetUint32,
            Native::DataViewGetBigInt64,
            Native::DataViewGetBigUint64,
            Native::DataViewGetFloat16,
            Native::DataViewGetFloat32,
            Native::DataViewGetFloat64,
            Native::DataViewSetInt8,
            Native::DataViewSetUint8,
            Native::DataViewSetInt16,
            Native::DataViewSetUint16,
            Native::DataViewSetInt32,
            Native::DataViewSetUint32,
            Native::DataViewSetBigInt64,
            Native::DataViewSetBigUint64,
            Native::DataViewSetFloat16,
            Native::DataViewSetFloat32,
            Native::DataViewSetFloat64,
        ],
    )?;
    to_string_tag(cx, prototype, "DataView")?;
    link_constructor(cx, constructor, prototype)
}

// ---- allocation ----

/// A new buffer object (`AllocateArrayBuffer` / `AllocateSharedArrayBuffer`
/// after the prototype lookup), rooted.
pub(crate) fn alloc_buffer(
    cx: &mut Cx<'_>,
    prototype: ObjectId,
    len: usize,
    max: Option<usize>,
    shared: bool,
) -> Result<ObjectId, Throw> {
    if len > MAX_BUFFER_LENGTH {
        return Err(error::range_error(cx, "invalid array buffer length"));
    }
    if max.is_some_and(|max| max > MAX_BUFFER_LENGTH) {
        return Err(error::range_error(cx, "invalid max array buffer length"));
    }
    let reserve = if shared {
        Buffer::shared_bytes(max.unwrap_or(len))
    } else {
        len
    };
    let tag = if shared {
        InternalTag::SharedArrayBuffer
    } else {
        InternalTag::ArrayBuffer
    };
    let object = cx
        .heap
        .alloc_internal_with(
            ObjectKind::Builtin,
            tag,
            Some(prototype),
            0,
            &[],
            0,
            0,
            size_of::<Buffer>() + reserve,
            || {
                let buffer = if shared {
                    Buffer::shared(len, max)
                } else {
                    Buffer::owned(len, max)
                };
                InternalData::Buffer(Box::new(buffer))
            },
        )
        .map_err(|error| error::heap_error(cx, error))?;
    cx.heap.roots().push(Value::object(object));
    Ok(object)
}

/// An `%ArrayBuffer%` of `len` zero bytes, rooted.
pub(crate) fn new_array_buffer(cx: &mut Cx<'_>, len: usize) -> Result<ObjectId, Throw> {
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayBufferPrototype);
    alloc_buffer(cx, prototype, len, None, false)
}

/// A fixed-length `ArrayBuffer` borrowing an asset until its first write.
pub(crate) fn new_static_array_buffer(
    cx: &mut Cx<'_>,
    bytes: &'static [u8],
) -> Result<ObjectId, Throw> {
    if bytes.len() > MAX_BUFFER_LENGTH {
        return Err(error::range_error(cx, "invalid array buffer length"));
    }
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayBufferPrototype);
    let buffer = Buffer {
        store: Store::Static(bytes),
        detached: false,
        max: None,
    };
    cx.heap
        .alloc_internal_with(
            ObjectKind::Builtin,
            InternalTag::ArrayBuffer,
            Some(prototype),
            0,
            &[],
            0,
            0,
            size_of::<Buffer>(),
            || InternalData::Buffer(Box::new(buffer)),
        )
        .map_err(|error| error::heap_error(cx, error))
}

/// Whether `value` is a buffer object (of either kind).
pub(crate) fn is_buffer(cx: &Cx<'_>, value: Value) -> bool {
    value.as_object().is_some_and(|object| {
        matches!(
            cx.heap.internal_tag(object),
            InternalTag::ArrayBuffer | InternalTag::SharedArrayBuffer
        )
    })
}

/// `$262.detachArrayBuffer` / `DetachArrayBuffer`.
pub(crate) fn detach(cx: &mut Cx<'_>, value: Value) -> Result<(), Throw> {
    match value.as_object() {
        Some(object) if cx.heap.internal_tag(object) == InternalTag::ArrayBuffer => {
            let buffer = typed::buffer_mut(cx.heap, object);
            let capacity = buffer.owned_bytes();
            buffer.store = Store::Owned(Vec::new());
            buffer.detached = true;
            cx.heap.payloads.resize_buffer(capacity, 0);
            Ok(())
        }
        _ => Err(error::type_error(cx, "not an ArrayBuffer")),
    }
}

/// The `ArrayBuffer` and `SharedArrayBuffer` constructors (25.1.4.1,
/// 25.2.3.1): the length and GetArrayBufferMaxByteLengthOption by
/// `ToIndex`, the length against the maximum, then (AllocateArrayBuffer)
/// the prototype from `new.target`, then the allocation limits.
fn construct(cx: &mut Cx<'_>, site: CallSite, shared: bool) -> Result<Value, Throw> {
    if !site.construct {
        return Err(error::type_error(cx, "must be called with new"));
    }
    let length = site.arg(cx, 0);
    let len = to_index(cx, length)?;
    let options = site.arg(cx, 1);
    let mut max = None;
    if let Some(options) = options.as_object() {
        let key = cx
            .heap
            .property_key("maxByteLength")
            .map_err(|error| error::heap_error(cx, error))?;
        let value = internal::get_property(cx, options, key)?;
        if !value.is_undefined() {
            let maximum = to_index(cx, value)?;
            if len > maximum {
                return Err(error::range_error(cx, "invalid array buffer max length"));
            }
            max = Some(maximum);
        }
    }
    let default = if shared {
        Intrinsic::SharedArrayBufferPrototype
    } else {
        Intrinsic::ArrayBufferPrototype
    };
    let prototype = internal::prototype_from_constructor(cx, site.new_target, default)?;
    if len > MAX_BUFFER_LENGTH as u64 {
        return Err(error::range_error(cx, "invalid array buffer length"));
    }
    if max.is_some_and(|max| max > MAX_BUFFER_LENGTH as u64) {
        return Err(error::range_error(cx, "invalid max array buffer length"));
    }
    alloc_buffer(
        cx,
        prototype,
        len as usize,
        max.map(|max| max as usize),
        shared,
    )
    .map(Value::object)
}

pub(super) fn array_buffer_constructor(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    construct(cx, site, false)
}

pub(super) fn shared_array_buffer_constructor(
    cx: &mut Cx<'_>,
    site: CallSite,
) -> Result<Value, Throw> {
    construct(cx, site, true)
}

pub(super) fn is_view(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let value = site.arg(cx, 0);
    Ok(Value::bool(value.as_object().is_some_and(|object| {
        cx.heap.object_kind(object) == ObjectKind::TypedArray
            || cx.heap.internal_tag(object) == InternalTag::DataView
    })))
}

// ---- ArrayBuffer.prototype ----

fn this_buffer(cx: &mut Cx<'_>, site: &CallSite, tag: InternalTag) -> Result<ObjectId, Throw> {
    let this = site.this(cx);
    match this.as_object() {
        Some(object) if cx.heap.internal_tag(object) == tag => Ok(object),
        _ => Err(error::object_expected(
            cx,
            if tag == InternalTag::ArrayBuffer {
                "ArrayBuffer"
            } else {
                "SharedArrayBuffer"
            },
        )),
    }
}

pub(super) fn byte_length(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::ArrayBuffer)?;
    Ok(Value::number(typed::buffer(cx.heap, object).len() as f64))
}

pub(super) fn max_byte_length(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::ArrayBuffer)?;
    let buffer = typed::buffer(cx.heap, object);
    // 25.1.6.4: 0 for a detached buffer.
    if buffer.detached {
        return Ok(Value::int32(0));
    }
    let max = buffer.max.unwrap_or(buffer.len());
    Ok(Value::number(max as f64))
}

pub(super) fn resizable(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::ArrayBuffer)?;
    Ok(Value::bool(typed::buffer(cx.heap, object).max.is_some()))
}

pub(super) fn detached(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::ArrayBuffer)?;
    Ok(Value::bool(typed::buffer(cx.heap, object).detached))
}

pub(super) fn resize(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::ArrayBuffer)?;
    // 25.1.6.6: the [[ArrayBufferMaxByteLength]] slot (a fixed-length buffer
    // has none), the length by `ToIndex`, then the detached check.
    let Some(max) = typed::buffer(cx.heap, object).max else {
        return Err(error::type_error(cx, "array buffer is not resizable"));
    };
    let length = site.arg(cx, 0);
    let len = to_index(cx, length)?;
    let buffer = typed::buffer(cx.heap, object);
    if buffer.detached {
        return Err(error::type_error(cx, "ArrayBuffer is detached"));
    }
    if len > max as u64 {
        return Err(error::range_error(cx, "invalid array buffer length"));
    }
    resize_owned(cx, object, len as usize)?;
    Ok(Value::UNDEFINED)
}

/// Changing the length within capacity needs no reservation. Admit growth
/// before modifying the store, including when transfer reuses it.
fn resize_owned(cx: &mut Cx<'_>, object: ObjectId, len: usize) -> Result<(), Throw> {
    let old = typed::buffer(cx.heap, object).owned_bytes();
    if len > old {
        cx.heap
            .charge(len - old, &[Value::object(object)])
            .map_err(|error| error::heap_error(cx, error))?;
    }
    let bytes = typed::buffer_mut(cx.heap, object)
        .owned_slice_mut()
        .expect("resizing an owned buffer");
    if len > old {
        bytes
            .try_reserve_exact(len - bytes.len())
            .map_err(|_| error::oom(cx.realm))?;
    }
    bytes.resize(len, 0);
    let new = bytes.capacity();
    cx.heap.payloads.resize_buffer(old, new);
    Ok(())
}

/// `start`/`end` arguments resolved against `len` (the slice methods).
fn range(cx: &mut Cx<'_>, site: &CallSite, len: usize) -> Result<(usize, usize), Throw> {
    let start = site.arg(cx, 0);
    let start = internal::to_integer_or_infinity(cx, start)?;
    let first = super::relative(start, len);
    let end = site.arg(cx, 1);
    let last = if end.is_undefined() {
        len
    } else {
        let end = internal::to_integer_or_infinity(cx, end)?;
        super::relative(end, len)
    };
    Ok((first, last.max(first)))
}

pub(super) fn slice(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::ArrayBuffer)?;
    if typed::buffer(cx.heap, object).detached {
        return Err(error::type_error(cx, "ArrayBuffer is detached"));
    }
    let len = typed::buffer(cx.heap, object).len();
    let (first, last) = range(cx, &site, len)?;
    // The conversions may already have written to or detached the source.
    // A still-static subrange can back an independent copy-on-write object.
    if let Some(bytes) = typed::buffer(cx.heap, object).static_bytes() {
        return new_static_array_buffer(cx, &bytes[first..last]).map(Value::object);
    }
    let result = new_array_buffer(cx, last - first)?;
    let source = typed::buffer(cx.heap, object);
    if source.detached {
        return Err(error::type_error(cx, "ArrayBuffer is detached"));
    }
    // The source may have shrunk during the conversions.
    let available = source.len().saturating_sub(first).min(last - first);
    let bytes = source.to_vec(first, available);
    typed::buffer_mut(cx.heap, result).write(0, &bytes);
    Ok(Value::object(result))
}

/// `ArrayBufferCopyAndDetach(O, newLength, preserveResizability)`.
fn transfer_buffer(cx: &mut Cx<'_>, site: CallSite, preserve: bool) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::ArrayBuffer)?;
    let length = site.arg(cx, 0);
    let len = if length.is_undefined() {
        typed::buffer(cx.heap, object).len() as u64
    } else {
        to_index(cx, length)?
    };
    let buffer = typed::buffer(cx.heap, object);
    if buffer.detached {
        return Err(error::type_error(cx, "ArrayBuffer is detached"));
    }
    let max = if preserve { buffer.max } else { None };
    // AllocateArrayBuffer: past the maximum is a RangeError.
    if max.is_some_and(|max| len > max as u64) {
        return Err(error::range_error(cx, "invalid array buffer length"));
    }
    if len > MAX_BUFFER_LENGTH as u64 {
        return Err(error::range_error(cx, "invalid array buffer length"));
    }
    let len = len as usize;
    if let Some(bytes) = buffer.static_bytes() {
        let result = if len <= bytes.len() {
            new_static_array_buffer(cx, &bytes[..len])?
        } else {
            let result = new_array_buffer(cx, 0)?;
            resize_owned(cx, result, len)?;
            typed::buffer_mut(cx.heap, result).write(0, bytes);
            result
        };
        detach(cx, Value::object(object))?;
        return Ok(Value::object(result));
    }
    let prototype = cx.realm.intrinsic(Intrinsic::ArrayBufferPrototype);
    let result = alloc_buffer(cx, prototype, 0, max, false)?;
    resize_owned(cx, object, len)?;
    // Move the existing charge with the bytes. Neither operation allocates.
    let source = typed::buffer_mut(cx.heap, object);
    source.detached = true;
    let store = core::mem::replace(&mut source.store, Store::Owned(Vec::new()));
    typed::buffer_mut(cx.heap, result).store = store;
    Ok(Value::object(result))
}

pub(super) fn transfer(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    transfer_buffer(cx, site, true)
}

pub(super) fn transfer_to_fixed_length(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    transfer_buffer(cx, site, false)
}

// ---- SharedArrayBuffer.prototype ----

pub(super) fn shared_byte_length(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::SharedArrayBuffer)?;
    Ok(Value::number(typed::buffer(cx.heap, object).len() as f64))
}

pub(super) fn growable(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::SharedArrayBuffer)?;
    Ok(Value::bool(typed::buffer(cx.heap, object).max.is_some()))
}

pub(super) fn shared_max_byte_length(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::SharedArrayBuffer)?;
    let buffer = typed::buffer(cx.heap, object);
    Ok(Value::number(buffer.max.unwrap_or(buffer.len()) as f64))
}

pub(super) fn grow(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::SharedArrayBuffer)?;
    // 25.2.5.3: the [[ArrayBufferMaxByteLength]] slot, then `ToIndex`.
    if typed::buffer(cx.heap, object).max.is_none() {
        return Err(error::type_error(cx, "array buffer is not resizable"));
    }
    let length = site.arg(cx, 0);
    let len = to_index(cx, length)?;
    let buffer = typed::buffer(cx.heap, object);
    let Store::Shared(shared) = &buffer.store else {
        unreachable!("a shared buffer");
    };
    if len > buffer.max.unwrap() as u64
        || (len as usize) < shared.len()
        || !shared.grow(len as usize)
    {
        return Err(error::range_error(cx, "invalid array buffer length"));
    }
    Ok(Value::UNDEFINED)
}

pub(super) fn shared_slice(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_buffer(cx, &site, InternalTag::SharedArrayBuffer)?;
    let len = typed::buffer(cx.heap, object).len();
    let (first, last) = range(cx, &site, len)?;
    let prototype = cx.realm.intrinsic(Intrinsic::SharedArrayBufferPrototype);
    let result = alloc_buffer(cx, prototype, last - first, None, true)?;
    let bytes = typed::buffer(cx.heap, object).to_vec(first, last - first);
    typed::buffer_mut(cx.heap, result).write(0, &bytes);
    Ok(Value::object(result))
}

// ---- DataView ----

/// `new DataView(buffer, byteOffset, byteLength)`.
pub(super) fn data_view_constructor(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    if !site.construct {
        return Err(error::type_error(cx, "must be called with new"));
    }
    let buffer = site.arg(cx, 0);
    if !is_buffer(cx, buffer) {
        return Err(error::object_expected(cx, "ArrayBuffer"));
    }
    let store = buffer.as_object().unwrap();
    let offset = site.arg(cx, 1);
    let offset = to_index(cx, offset)?;
    if typed::buffer(cx.heap, store).detached {
        return Err(error::type_error(cx, "ArrayBuffer is detached"));
    }
    let len = typed::buffer(cx.heap, store).len();
    if offset > len as u64 {
        return Err(error::range_error(cx, "invalid byteOffset"));
    }
    let offset = offset as usize;
    let fixed = {
        let buffer = typed::buffer(cx.heap, store);
        buffer.max.is_none() || buffer.is_shared()
    };
    let byte_length = site.arg(cx, 2);
    let length = if byte_length.is_undefined() {
        fixed.then_some(len - offset)
    } else {
        let length = to_index(cx, byte_length)?;
        if length > (len - offset) as u64 {
            return Err(error::range_error(cx, "invalid byteLength"));
        }
        Some(length as usize)
    };
    let prototype =
        internal::prototype_from_constructor(cx, site.new_target, Intrinsic::DataViewPrototype)?;
    // The prototype lookup may have detached or shrunk the buffer.
    let current = typed::buffer(cx.heap, store);
    if current.detached {
        return Err(error::type_error(cx, "ArrayBuffer is detached"));
    }
    let len = current.len();
    if offset > len || length.is_some_and(|length| offset + length > len) {
        return Err(error::range_error(cx, "invalid byteOffset or byteLength"));
    }
    let view = View {
        kind: ElementKind::Uint8,
        byte_offset: offset,
        length,
    };
    cx.heap
        .alloc_internal(
            ObjectKind::Builtin,
            InternalTag::DataView,
            Some(prototype),
            0,
            &[buffer],
            InternalData::View(view),
            0,
        )
        .map(Value::object)
        .map_err(|error| error::heap_error(cx, error))
}

fn this_view(cx: &mut Cx<'_>, site: &CallSite) -> Result<ObjectId, Throw> {
    let this = site.this(cx);
    match this.as_object() {
        Some(object) if cx.heap.internal_tag(object) == InternalTag::DataView => Ok(object),
        _ => Err(error::type_error(cx, "not a DataView")),
    }
}

/// The view's byte length, or a `TypeError` when it is out of bounds.
fn view_length(cx: &mut Cx<'_>, object: ObjectId) -> Result<usize, Throw> {
    let (view, store) = typed::view(cx.heap, object);
    let buffer = typed::buffer(cx.heap, store);
    match view.current_length(buffer.len(), buffer.detached, 1) {
        Some(length) => Ok(length),
        None => Err(error::type_error(cx, "ArrayBuffer is detached or resized")),
    }
}

/// The `get`/`set` methods' `this` (QuickJS's `JS_GetOpaque2`).
fn this_view_method(cx: &mut Cx<'_>, site: &CallSite) -> Result<ObjectId, Throw> {
    let this = site.this(cx);
    match this.as_object() {
        Some(object) if cx.heap.internal_tag(object) == InternalTag::DataView => Ok(object),
        _ => Err(error::object_expected(cx, "DataView")),
    }
}

pub(super) fn data_view_buffer(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_view(cx, &site)?;
    Ok(cx.heap.internal_slot(object, 0))
}

pub(super) fn data_view_byte_length(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_view(cx, &site)?;
    view_length(cx, object).map(|length| Value::number(length as f64))
}

pub(super) fn data_view_byte_offset(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
    let object = this_view(cx, &site)?;
    view_length(cx, object)?;
    let (view, _) = typed::view(cx.heap, object);
    Ok(Value::number(view.byte_offset as f64))
}

/// `GetViewValue(view, requestIndex, isLittleEndian, type)`.
fn get_value(cx: &mut Cx<'_>, site: CallSite, kind: ElementKind) -> Result<Value, Throw> {
    let object = this_view_method(cx, &site)?;
    let index = site.arg(cx, 0);
    let index = to_index(cx, index)?;
    let little = site.arg(cx, 1);
    let little = ops::to_boolean(cx.heap, little);
    let size = kind.size();
    // IsViewOutOfBounds, then the index against the view's length.
    let length = view_length(cx, object)?;
    if index + size as u64 > length as u64 {
        return Err(error::range_error(cx, "out of bound"));
    }
    let (view, store) = typed::view(cx.heap, object);
    let mut bytes = [0u8; 8];
    typed::buffer(cx.heap, store).read(view.byte_offset + index as usize, &mut bytes[..size]);
    if !little {
        bytes[..size].reverse();
    }
    typed::decode(cx, kind, &bytes[..size])
}

/// `SetViewValue(view, requestIndex, isLittleEndian, type, value)`.
fn set_value(cx: &mut Cx<'_>, site: CallSite, kind: ElementKind) -> Result<Value, Throw> {
    let object = this_view_method(cx, &site)?;
    let index = site.arg(cx, 0);
    let index = to_index(cx, index)?;
    let value = site.arg(cx, 1);
    let mut bytes = typed::convert(cx, kind, value)?;
    let little = site.arg(cx, 2);
    let little = ops::to_boolean(cx.heap, little);
    let size = kind.size();
    // IsViewOutOfBounds, then the index against the view's length.
    let length = view_length(cx, object)?;
    if index + size as u64 > length as u64 {
        return Err(error::range_error(cx, "out of bound"));
    }
    if !little {
        bytes[..size].reverse();
    }
    let (view, store) = typed::view(cx.heap, object);
    typed::write(cx, store, view.byte_offset + index as usize, &bytes[..size])?;
    Ok(Value::UNDEFINED)
}

macro_rules! view_methods {
    ($($get:ident, $set:ident => $kind:ident;)*) => {
        $(
            pub(super) fn $get(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
                get_value(cx, site, ElementKind::$kind)
            }
            pub(super) fn $set(cx: &mut Cx<'_>, site: CallSite) -> Result<Value, Throw> {
                set_value(cx, site, ElementKind::$kind)
            }
        )*
    };
}

view_methods! {
    get_int8, set_int8 => Int8;
    get_uint8, set_uint8 => Uint8;
    get_int16, set_int16 => Int16;
    get_uint16, set_uint16 => Uint16;
    get_int32, set_int32 => Int32;
    get_uint32, set_uint32 => Uint32;
    get_float16, set_float16 => Float16;
    get_float32, set_float32 => Float32;
    get_float64, set_float64 => Float64;
    get_big_int64, set_big_int64 => BigInt64;
    get_big_uint64, set_big_uint64 => BigUint64;
}
