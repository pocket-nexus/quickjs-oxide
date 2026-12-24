//! Typed-array elements: the integer-indexed exotic object's element reads and
//! writes, the element conversions, and the loop's inline paths.

use alloc::vec::Vec;

use super::{Cx, Throw, error, number, ops};
use crate::heap::Heap;
use crate::heap::arena::Arena;
use crate::heap::buffer::{Buffer, ElementKind, Store, View};
use crate::heap::object::{Internal, InternalData, ObjectHeader};
use crate::value::{ObjectId, Value};
use crate::vm::bigint::Big;
use crate::{KeyKind, PropertyKey};

/// The view record and buffer object of a typed array or `DataView`.
#[inline]
pub(crate) fn view(heap: &Heap, object: ObjectId) -> (View, ObjectId) {
    let internal = heap.internal(object);
    let InternalData::View(view) = internal.data else {
        unreachable!("a view");
    };
    (view, internal.slots[0].as_object().unwrap())
}

#[inline]
pub(crate) fn buffer(heap: &Heap, buffer: ObjectId) -> &Buffer {
    match &heap.internal(buffer).data {
        InternalData::Buffer(buffer) => buffer,
        _ => unreachable!("a buffer"),
    }
}

#[inline]
pub(crate) fn buffer_mut(heap: &mut Heap, buffer: ObjectId) -> &mut Buffer {
    match &mut heap.internal_mut(buffer).data {
        InternalData::Buffer(buffer) => buffer,
        _ => unreachable!("a buffer"),
    }
}

/// Admit a non-empty write after conversions and bounds checks. The
/// backing belongs to the buffer object, so every alias follows the switch.
#[inline]
pub(crate) fn writable<'a>(cx: &'a mut Cx<'_>, id: ObjectId) -> Result<&'a mut Buffer, Throw> {
    if let Some(bytes) = buffer(cx.heap, id).static_bytes() {
        materialize(cx, id, bytes)?;
    }
    Ok(buffer_mut(cx.heap, id))
}

/// The safepoint can move the record. Hold only the static slice across it,
/// and keep the old store intact until the whole allocation has succeeded.
#[cold]
fn materialize(cx: &mut Cx<'_>, id: ObjectId, bytes: &'static [u8]) -> Result<(), Throw> {
    cx.heap
        .charge(bytes.len(), &[Value::object(id)])
        .map_err(|error| error::heap_error(cx, error))?;
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(|_| error::oom(cx.realm))?;
    owned.extend_from_slice(bytes);
    cx.heap.payloads.resize_buffer(0, owned.capacity());
    buffer_mut(cx.heap, id).store = Store::Owned(owned);
    Ok(())
}

/// The range has already been checked by the caller. An empty write does
/// not need a private copy.
pub(crate) fn write(
    cx: &mut Cx<'_>,
    id: ObjectId,
    offset: usize,
    bytes: &[u8],
) -> Result<(), Throw> {
    if !bytes.is_empty() {
        writable(cx, id)?.write(offset, bytes);
    }
    Ok(())
}

/// A typed array's length, or `None` when it is out of bounds or its
/// buffer is detached (`IsTypedArrayOutOfBounds`).
#[inline]
pub(crate) fn length(heap: &Heap, object: ObjectId) -> Option<usize> {
    let (view, store) = view(heap, object);
    let buffer = buffer(heap, store);
    view.current_length(buffer.len(), buffer.detached, view.kind.size())
}

/// `IsTypedArrayFixedLength(O)`.
pub(crate) fn fixed_length(heap: &Heap, object: ObjectId) -> bool {
    let (view, store) = view(heap, object);
    let buffer = buffer(heap, store);
    view.length.is_some() && (buffer.max.is_none() || buffer.is_shared())
}

/// `CanonicalNumericIndexString` of a key: the number it names, if any.
pub(crate) fn numeric_index(heap: &Heap, key: PropertyKey) -> Option<f64> {
    match key.kind() {
        KeyKind::Index(index) => Some(f64::from(index)),
        KeyKind::Symbol(_) => None,
        KeyKind::String(id) => {
            let record = heap.string(id);
            let repr = record.repr();
            if repr.is_empty() {
                return None;
            }
            let first = repr.unit(0);
            if !(first == u16::from(b'-')
                || first == u16::from(b'I')
                || first == u16::from(b'N')
                || (u16::from(b'0')..=u16::from(b'9')).contains(&first))
            {
                return None;
            }
            let units: Vec<u16> = repr.units().collect();
            if units == "-0".encode_utf16().collect::<Vec<_>>() {
                return Some(-0.0);
            }
            let value = number::parse(&units);
            let text = number::to_string(value);
            (text.encode_utf16().eq(units.iter().copied())).then_some(value)
        }
    }
}

/// `IsValidIntegerIndex(O, index)`: the element position.
#[inline]
pub(crate) fn valid_index(heap: &Heap, object: ObjectId, index: f64) -> Option<usize> {
    if crate::float::fract(index) != 0.0
        || (index == 0.0 && index.is_sign_negative())
        || index < 0.0
    {
        return None;
    }
    let length = length(heap, object)?;
    (index < length as f64).then_some(index as usize)
}

/// Decodes element bytes (little-endian).
#[inline]
pub(crate) fn decode(cx: &mut Cx<'_>, kind: ElementKind, bytes: &[u8]) -> Result<Value, Throw> {
    let mut raw = [0u8; 8];
    raw[..bytes.len()].copy_from_slice(bytes);
    Ok(match kind {
        ElementKind::Int8 => Value::int32(i32::from(raw[0] as i8)),
        ElementKind::Uint8 | ElementKind::Uint8Clamped => Value::int32(i32::from(raw[0])),
        ElementKind::Int16 => Value::int32(i32::from(i16::from_le_bytes([raw[0], raw[1]]))),
        ElementKind::Uint16 => Value::int32(i32::from(u16::from_le_bytes([raw[0], raw[1]]))),
        ElementKind::Int32 => Value::int32(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])),
        ElementKind::Uint32 => number::number(f64::from(u32::from_le_bytes([
            raw[0], raw[1], raw[2], raw[3],
        ]))),
        ElementKind::Float16 => number::number(number::from_float16_bits(u16::from_le_bytes([
            raw[0], raw[1],
        ]))),
        ElementKind::Float32 => Value::number(f64::from(f32::from_le_bytes([
            raw[0], raw[1], raw[2], raw[3],
        ]))),
        ElementKind::Float64 => Value::number(f64::from_le_bytes(raw)),
        ElementKind::BigInt64 => {
            let value = i64::from_le_bytes(raw);
            return alloc_big(cx, Big::from_i64(value));
        }
        ElementKind::BigUint64 => {
            let value = u64::from_le_bytes(raw);
            return alloc_big(cx, Big::from_u64(value));
        }
    })
}

fn alloc_big(cx: &mut Cx<'_>, big: Big) -> Result<Value, Throw> {
    cx.heap
        .alloc_bigint(big.negative, &big.limbs)
        .map(Value::bigint)
        .map_err(|error| error::heap_error(cx, error))
}

/// The low 64 bits of a BigInt, two's complement.
pub(crate) fn bigint_bits(heap: &Heap, value: Value) -> u64 {
    let record = heap.bigint(value.as_bigint().unwrap());
    let low = record.limbs.first().copied().unwrap_or(0);
    if record.negative {
        low.wrapping_neg()
    } else {
        low
    }
}

/// `ToUint8Clamp`.
fn uint8_clamp(value: f64) -> u8 {
    if value.is_nan() || value <= 0.0 {
        return 0;
    }
    if value >= 255.0 {
        return 255;
    }
    let floor = crate::float::floor(value);
    let half = floor + 0.5;
    if value < half {
        floor as u8
    } else if value > half {
        floor as u8 + 1
    } else if (floor as u8).is_multiple_of(2) {
        floor as u8
    } else {
        floor as u8 + 1
    }
}

/// Encodes a number (or for the BigInt kinds the 64-bit pattern in
/// `bits`) as element bytes; returns the byte count.
#[inline]
pub(crate) fn encode_number(kind: ElementKind, value: f64, out: &mut [u8; 8]) -> usize {
    match kind {
        ElementKind::Int8 | ElementKind::Uint8 => out[0] = number::to_int32(value) as u8,
        ElementKind::Uint8Clamped => out[0] = uint8_clamp(value),
        ElementKind::Int16 | ElementKind::Uint16 => {
            out[..2].copy_from_slice(&(number::to_int32(value) as u16).to_le_bytes())
        }
        ElementKind::Int32 | ElementKind::Uint32 => {
            out[..4].copy_from_slice(&number::to_int32(value).to_le_bytes())
        }
        ElementKind::Float16 => {
            out[..2].copy_from_slice(&number::to_float16_bits(value).to_le_bytes())
        }
        ElementKind::Float32 => out[..4].copy_from_slice(&(value as f32).to_le_bytes()),
        ElementKind::Float64 => out.copy_from_slice(&value.to_le_bytes()),
        ElementKind::BigInt64 | ElementKind::BigUint64 => unreachable!("a number kind"),
    }
    kind.size()
}

/// Converts `value` for storing in a `kind` element: `ToNumber` or
/// `ToBigInt`, which may run JavaScript. Returns the bytes.
pub(crate) fn convert(cx: &mut Cx<'_>, kind: ElementKind, value: Value) -> Result<[u8; 8], Throw> {
    let mut out = [0u8; 8];
    if kind.is_bigint() {
        let big = crate::builtins::to_bigint(cx, value)?;
        out.copy_from_slice(&bigint_bits(cx.heap, big).to_le_bytes());
    } else {
        let number = ops::to_number(cx, value)?;
        encode_number(kind, number, &mut out);
    }
    Ok(out)
}

/// `TypedArrayGetElement(O, index)`.
pub(crate) fn get_element(
    cx: &mut Cx<'_>,
    object: ObjectId,
    index: f64,
) -> Result<Option<Value>, Throw> {
    let Some(position) = valid_index(cx.heap, object, index) else {
        return Ok(None);
    };
    let (view, store) = view(cx.heap, object);
    let size = view.kind.size();
    let mut bytes = [0u8; 8];
    buffer(cx.heap, store).read(view.byte_offset + position * size, &mut bytes[..size]);
    decode(cx, view.kind, &bytes[..size]).map(Some)
}

/// `TypedArraySetElement(O, index, value)`: converts first, then writes if
/// the index is (still) valid.
pub(crate) fn set_element(
    cx: &mut Cx<'_>,
    object: ObjectId,
    index: f64,
    value: Value,
) -> Result<(), Throw> {
    let (view, store) = view(cx.heap, object);
    let bytes = convert(cx, view.kind, value)?;
    let Some(position) = valid_index(cx.heap, object, index) else {
        return Ok(());
    };
    let size = view.kind.size();
    write(
        cx,
        store,
        view.byte_offset + position * size,
        &bytes[..size],
    )
}

// ---- the loop's inline paths ----

/// The fast paths borrow no register storage and perform no allocation or
/// JavaScript call. The loop can keep its register window across a hit.
#[inline(always)]
fn fast_internal<'a>(
    objects: &Arena<ObjectHeader>,
    internals: &'a Arena<Internal>,
    object: ObjectId,
) -> &'a Internal {
    let header = objects.get(object.index());
    debug_assert!(header.kind.has_internal(), "{:?}", header.kind);
    internals.get(header.payload)
}

/// Decodes an IEEE-754 binary16 element out of line so rare `Float16Array`
/// reads do not bloat `fast_get`.
#[cold]
#[inline(never)]
fn decode_float16(raw: [u8; 2]) -> Value {
    number::number(number::from_float16_bits(u16::from_le_bytes(raw)))
}

/// Handles `fast_set` writes that need double-to-integer conversion,
/// clamping, or binary16 encoding. Tail-called from `fast_set` so the hot
/// integer and float stores need no callee-saved spills across a call.
#[cold]
#[inline(never)]
fn fast_set_cold(
    bytes: &mut [u8],
    kind: ElementKind,
    byte_offset: usize,
    index: usize,
    value: Value,
) -> bool {
    let number = match value.as_int32() {
        Some(int) => f64::from(int),
        None => f64::from_bits(value.bits()),
    };
    let to_i32 = |n: f64| -> i32 {
        if n.is_finite() && n.abs() < 4_294_967_296.0 {
            n as i64 as i32
        } else {
            number::to_uint32(n) as i32
        }
    };
    match kind {
        ElementKind::Int32 | ElementKind::Uint32 => {
            if let Some(slot) = bytes
                .as_chunks_mut::<4>()
                .0
                .get_mut((byte_offset >> 2) + index)
            {
                *slot = to_i32(number).to_le_bytes();
            }
        }
        ElementKind::Uint8 | ElementKind::Int8 => {
            if let Some(slot) = bytes.get_mut(byte_offset + index) {
                *slot = to_i32(number) as u8;
            }
        }
        ElementKind::Int16 | ElementKind::Uint16 => {
            if let Some(slot) = bytes
                .as_chunks_mut::<2>()
                .0
                .get_mut((byte_offset >> 1) + index)
            {
                *slot = (to_i32(number) as u16).to_le_bytes();
            }
        }
        ElementKind::Uint8Clamped => {
            if let Some(slot) = bytes.get_mut(byte_offset + index) {
                *slot = uint8_clamp(number);
            }
        }
        ElementKind::Float16 => {
            if let Some(slot) = bytes
                .as_chunks_mut::<2>()
                .0
                .get_mut((byte_offset >> 1) + index)
            {
                *slot = number::to_float16_bits(number).to_le_bytes();
            }
        }
        _ => unreachable!("only double-to-int, clamped and float16 enter fast_set_cold"),
    }
    true
}

/// Reads one numeric element from `bytes` at aligned `byte_offset + index * size`.
/// Returns `None` for BigInt kinds or an out-of-range slice.
#[inline(always)]
fn fast_read_element(
    kind: ElementKind,
    bytes: &[u8],
    byte_offset: usize,
    index: usize,
) -> Option<Value> {
    match kind {
        ElementKind::Int32 => {
            debug_assert_eq!(byte_offset & 3, 0);
            let &raw = bytes.as_chunks::<4>().0.get((byte_offset >> 2) + index)?;
            Some(Value::int32(i32::from_le_bytes(raw)))
        }
        ElementKind::Uint8 | ElementKind::Uint8Clamped => {
            Some(Value::int32(i32::from(*bytes.get(byte_offset + index)?)))
        }
        ElementKind::Int8 => Some(Value::int32(i32::from(
            *bytes.get(byte_offset + index)? as i8
        ))),
        ElementKind::Uint16 => {
            debug_assert_eq!(byte_offset & 1, 0);
            let &raw = bytes.as_chunks::<2>().0.get((byte_offset >> 1) + index)?;
            Some(Value::int32(i32::from(u16::from_le_bytes(raw))))
        }
        ElementKind::Int16 => {
            debug_assert_eq!(byte_offset & 1, 0);
            let &raw = bytes.as_chunks::<2>().0.get((byte_offset >> 1) + index)?;
            Some(Value::int32(i32::from(i16::from_le_bytes(raw))))
        }
        ElementKind::Uint32 => {
            debug_assert_eq!(byte_offset & 3, 0);
            let &raw = bytes.as_chunks::<4>().0.get((byte_offset >> 2) + index)?;
            let value = u32::from_le_bytes(raw);
            Some(if value <= i32::MAX as u32 {
                Value::int32(value as i32)
            } else {
                Value::number(f64::from(value))
            })
        }
        ElementKind::Float32 => {
            debug_assert_eq!(byte_offset & 3, 0);
            let &raw = bytes.as_chunks::<4>().0.get((byte_offset >> 2) + index)?;
            Some(Value::number(f64::from(f32::from_le_bytes(raw))))
        }
        ElementKind::Float64 => {
            debug_assert_eq!(byte_offset & 7, 0);
            let &raw = bytes.as_chunks::<8>().0.get((byte_offset >> 3) + index)?;
            Some(Value::number(f64::from_le_bytes(raw)))
        }
        ElementKind::Float16 => {
            debug_assert_eq!(byte_offset & 1, 0);
            let &raw = bytes.as_chunks::<2>().0.get((byte_offset >> 1) + index)?;
            Some(decode_float16(raw))
        }
        ElementKind::BigInt64 | ElementKind::BigUint64 => None,
    }
}

/// Writes one numeric `value` (already known to satisfy `Value::is_number` and
/// `!kind.is_bigint()`) into `bytes` at aligned `byte_offset + index * size`.
#[inline(always)]
fn fast_write_element(
    kind: ElementKind,
    bytes: &mut [u8],
    byte_offset: usize,
    index: usize,
    value: Value,
) -> bool {
    match kind {
        ElementKind::Int32 | ElementKind::Uint32 => {
            debug_assert_eq!(byte_offset & 3, 0);
            let Some(int) = value.as_int32() else {
                return fast_set_cold(bytes, kind, byte_offset, index, value);
            };
            if let Some(slot) = bytes
                .as_chunks_mut::<4>()
                .0
                .get_mut((byte_offset >> 2) + index)
            {
                *slot = int.to_le_bytes();
            }
        }
        ElementKind::Uint8 | ElementKind::Int8 => {
            let Some(int) = value.as_int32() else {
                return fast_set_cold(bytes, kind, byte_offset, index, value);
            };
            if let Some(slot) = bytes.get_mut(byte_offset + index) {
                *slot = int as u8;
            }
        }
        ElementKind::Int16 | ElementKind::Uint16 => {
            debug_assert_eq!(byte_offset & 1, 0);
            let Some(int) = value.as_int32() else {
                return fast_set_cold(bytes, kind, byte_offset, index, value);
            };
            if let Some(slot) = bytes
                .as_chunks_mut::<2>()
                .0
                .get_mut((byte_offset >> 1) + index)
            {
                *slot = (int as u16).to_le_bytes();
            }
        }
        ElementKind::Float32 => {
            debug_assert_eq!(byte_offset & 3, 0);
            let float = match value.as_int32() {
                None => f64::from_bits(value.bits()) as f32,
                Some(int) => int as f32,
            };
            if let Some(slot) = bytes
                .as_chunks_mut::<4>()
                .0
                .get_mut((byte_offset >> 2) + index)
            {
                *slot = float.to_le_bytes();
            }
        }
        ElementKind::Float64 => {
            debug_assert_eq!(byte_offset & 7, 0);
            let raw = match value.as_int32() {
                None => value.bits().to_le_bytes(),
                Some(int) => f64::from(int).to_le_bytes(),
            };
            if let Some(slot) = bytes
                .as_chunks_mut::<8>()
                .0
                .get_mut((byte_offset >> 3) + index)
            {
                *slot = raw;
            }
        }
        ElementKind::Uint8Clamped => {
            let Some(int) = value.as_int32() else {
                return fast_set_cold(bytes, kind, byte_offset, index, value);
            };
            if let Some(slot) = bytes.get_mut(byte_offset + index) {
                *slot = int.clamp(0, 255) as u8;
            }
        }
        ElementKind::Float16 => {
            debug_assert_eq!(byte_offset & 1, 0);
            return fast_set_cold(bytes, kind, byte_offset, index, value);
        }
        ElementKind::BigInt64 | ElementKind::BigUint64 => unreachable!("bigint rejected above"),
    }
    true
}

/// Dynamic-length read path for fixed-length or length-tracking views over an
/// owned resizable `ArrayBuffer`, kept out of line from the fixed-length hot
/// path while preserving whole-view out-of-bounds and detach checks.
#[cold]
#[inline(never)]
fn fast_get_resizable(view: View, bytes: &[u8], detached: bool, index: u32) -> Option<Value> {
    let size = view.kind.size();
    let length = view.current_length(bytes.len(), detached, size)?;
    let index = index as usize;
    if index >= length {
        return None;
    }
    fast_read_element(view.kind, bytes, view.byte_offset, index)
}

/// Dynamic-length write path for fixed-length or length-tracking views over an
/// owned resizable `ArrayBuffer`. `value.is_number()` and `!view.kind.is_bigint()`
/// have already been checked by `fast_set`.
#[cold]
#[inline(never)]
fn fast_set_resizable(
    view: View,
    bytes: &mut [u8],
    detached: bool,
    index: u32,
    value: Value,
) -> bool {
    let size = view.kind.size();
    let Some(length) = view.current_length(bytes.len(), detached, size) else {
        // Detached or shrunk out of bounds: drop write after `ToNumber`,
        // which a number needs none of.
        return true;
    };
    let index = index as usize;
    if index >= length {
        return true;
    }
    fast_write_element(view.kind, bytes, view.byte_offset, index, value)
}

/// `a[i]` for a typed array and an int32 index: the element, or `None` to take
/// the slow path (shared buffers, BigInt kinds, out-of-range or detached reads,
/// which give `undefined` there). Fixed-length non-resizable views skip
/// `View::current_length`; resizable owned buffers validate via
/// `fast_get_resizable`.
#[inline(never)]
pub(crate) fn fast_get(
    objects: &Arena<ObjectHeader>,
    internals: &Arena<Internal>,
    object: ObjectId,
    index: u32,
) -> Option<Value> {
    let internal = fast_internal(objects, internals, object);
    let InternalData::View(view) = internal.data else {
        return None;
    };
    let buffer_id = internal.slots.first()?.as_object()?;
    let InternalData::Buffer(store) = &fast_internal(objects, internals, buffer_id).data else {
        return None;
    };
    let bytes = store.owned_slice()?;
    if store.max.is_none()
        && let Some(length) = view.length
    {
        let index = index as usize;
        if store.detached || index >= length {
            return None;
        }
        return fast_read_element(view.kind, bytes, view.byte_offset, index);
    }
    fast_get_resizable(view, bytes, store.detached, index)
}

/// `a[i] = v` for an owned numeric typed array, an int32 index and a number:
/// whether it was done (otherwise the slow path handles shared buffers, static
/// copy-on-write buffers, BigInt kinds, and non-number conversions).
#[inline(never)]
pub(crate) fn fast_set(
    objects: &Arena<ObjectHeader>,
    internals: &mut Arena<Internal>,
    object: ObjectId,
    index: u32,
    value: Value,
) -> bool {
    if !value.is_number() {
        return false;
    }
    let internal = fast_internal(objects, internals, object);
    let InternalData::View(view) = internal.data else {
        return false;
    };
    if view.kind.is_bigint() {
        return false;
    }
    let Some(store) = internal.slots.first().and_then(|slot| slot.as_object()) else {
        return false;
    };
    let header = objects.get(store.index());
    debug_assert!(header.kind.has_internal(), "{:?}", header.kind);
    let InternalData::Buffer(buffer) = &mut internals.get_mut(header.payload).data else {
        return false;
    };
    // Shared bytes need atomic writes. A borrowed asset needs the slow path
    // to check the index before it can allocate a private copy.
    let detached = buffer.detached;
    let resizable = buffer.max.is_some();
    let Some(bytes) = buffer.owned_slice_mut() else {
        return false;
    };
    if !resizable && let Some(length) = view.length {
        let index = index as usize;
        if detached || index >= length {
            // A write to a detached or out-of-bounds fixed-length numeric view
            // is dropped after `ToNumber`, which a number needs none of.
            return true;
        }
        return fast_write_element(view.kind, bytes, view.byte_offset, index, value);
    }
    fast_set_resizable(view, bytes, detached, index, value)
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;

    use super::*;
    use crate::heap::object::{InternalTag, ObjectKind};
    use crate::value::CANONICAL_NAN;

    fn alloc_buffer_obj(heap: &mut Heap, buf: Buffer, shared: bool) -> ObjectId {
        let tag = if shared {
            InternalTag::SharedArrayBuffer
        } else {
            InternalTag::ArrayBuffer
        };
        let id = heap
            .alloc_internal(
                ObjectKind::Builtin,
                tag,
                None,
                0,
                &[],
                InternalData::Buffer(Box::new(buf)),
                0,
            )
            .unwrap();
        heap.roots().push(Value::object(id));
        id
    }

    fn alloc_typed_view(
        heap: &mut Heap,
        buffer_id: ObjectId,
        kind: ElementKind,
        byte_offset: usize,
        length: Option<usize>,
    ) -> ObjectId {
        let id = heap
            .alloc_internal(
                ObjectKind::TypedArray,
                InternalTag::TypedArray,
                None,
                0,
                &[Value::object(buffer_id)],
                InternalData::View(View {
                    kind,
                    byte_offset,
                    length,
                }),
                0,
            )
            .unwrap();
        heap.roots().push(Value::object(id));
        id
    }

    fn call_get(heap: &Heap, object: ObjectId, index: u32) -> Option<Value> {
        fast_get(&heap.objects, &heap.payloads.internals, object, index)
    }

    fn call_set(heap: &mut Heap, object: ObjectId, index: u32, value: Value) -> bool {
        fast_set(
            &heap.objects,
            &mut heap.payloads.internals,
            object,
            index,
            value,
        )
    }

    #[test]
    fn fast_get_and_set_cover_all_numeric_fixed_length_kinds() {
        let mut heap = Heap::new(crate::HeapLimits::default());

        // Int8 & Uint8 (int32 + double conversions + wrapping)
        for kind in [ElementKind::Int8, ElementKind::Uint8] {
            let buf = alloc_buffer_obj(&mut heap, Buffer::owned(8, None), false);
            let arr = alloc_typed_view(&mut heap, buf, kind, 2, Some(4));
            assert!(call_set(&mut heap, arr, 0, Value::int32(-1)));
            assert!(call_set(&mut heap, arr, 1, Value::int32(257)));
            assert!(call_set(
                &mut heap,
                arr,
                2,
                Value::number(4_294_967_296.0 + 130.9)
            ));
            assert!(call_set(&mut heap, arr, 3, Value::number(f64::NAN)));
            let expected = if kind == ElementKind::Int8 {
                [-1, 1, -126, 0]
            } else {
                [255, 1, 130, 0]
            };
            for (i, want) in expected.into_iter().enumerate() {
                assert_eq!(call_get(&heap, arr, i as u32), Some(Value::int32(want)));
            }
            // Out-of-bounds read/write do not touch neighboring buffer bytes.
            assert_eq!(call_get(&heap, arr, 4), None);
            assert!(call_set(&mut heap, arr, 4, Value::int32(99)));
            assert_eq!(buffer(&heap, buf).owned_slice().unwrap()[6], 0);
        }

        // Uint8Clamped (int32 clamp + double round-half-to-even + NaN/Inf)
        let buf = alloc_buffer_obj(&mut heap, Buffer::owned(10, None), false);
        let clamped = alloc_typed_view(&mut heap, buf, ElementKind::Uint8Clamped, 1, Some(8));
        let cases = [
            (Value::int32(-5), 0),
            (Value::int32(300), 255),
            (Value::int32(42), 42),
            (Value::number(0.5), 0),
            (Value::number(1.5), 2),
            (Value::number(2.5), 2),
            (Value::number(254.5), 254),
            (Value::number(f64::NAN), 0),
        ];
        for (i, (val, want)) in cases.into_iter().enumerate() {
            assert!(call_set(&mut heap, clamped, i as u32, val));
            assert_eq!(call_get(&heap, clamped, i as u32), Some(Value::int32(want)));
        }

        // Int16 & Uint16 with nonzero aligned offset and trailing unaligned buffer bytes
        for kind in [ElementKind::Int16, ElementKind::Uint16] {
            let buf = alloc_buffer_obj(&mut heap, Buffer::owned(11, None), false);
            let arr = alloc_typed_view(&mut heap, buf, kind, 2, Some(4));
            assert!(call_set(&mut heap, arr, 0, Value::int32(-1)));
            assert!(call_set(&mut heap, arr, 1, Value::int32(0x1_0005)));
            assert!(call_set(&mut heap, arr, 2, Value::number(32_768.9)));
            assert!(call_set(&mut heap, arr, 3, Value::number(f64::INFINITY)));
            let expected = if kind == ElementKind::Int16 {
                [-1, 5, -32768, 0]
            } else {
                [65535, 5, 32768, 0]
            };
            for (i, want) in expected.into_iter().enumerate() {
                assert_eq!(call_get(&heap, arr, i as u32), Some(Value::int32(want)));
            }
            assert_eq!(call_get(&heap, arr, 4), None);
        }

        // Int32 & Uint32 (including >= 2^31 double values and large wrap)
        let buf = alloc_buffer_obj(&mut heap, Buffer::owned(22, None), false);
        let i32a = alloc_typed_view(&mut heap, buf, ElementKind::Int32, 4, Some(4));
        let u32a = alloc_typed_view(&mut heap, buf, ElementKind::Uint32, 4, Some(4));
        assert!(call_set(&mut heap, i32a, 0, Value::int32(i32::MAX)));
        assert!(call_set(&mut heap, i32a, 1, Value::int32(i32::MIN)));
        assert!(call_set(&mut heap, u32a, 2, Value::number(4_294_967_295.0)));
        assert!(call_set(
            &mut heap,
            u32a,
            3,
            Value::number(-4_294_967_295.9)
        ));
        assert_eq!(call_get(&heap, i32a, 0), Some(Value::int32(i32::MAX)));
        assert_eq!(call_get(&heap, u32a, 0), Some(Value::int32(i32::MAX)));
        assert_eq!(call_get(&heap, i32a, 1), Some(Value::int32(i32::MIN)));
        assert_eq!(
            call_get(&heap, u32a, 1),
            Some(Value::number(2_147_483_648.0))
        );
        assert_eq!(call_get(&heap, i32a, 2), Some(Value::int32(-1)));
        assert_eq!(
            call_get(&heap, u32a, 2),
            Some(Value::number(4_294_967_295.0))
        );
        assert_eq!(call_get(&heap, u32a, 3), Some(Value::int32(1)));
        assert_eq!(call_get(&heap, i32a, 4), None);

        // Float16
        let buf = alloc_buffer_obj(&mut heap, Buffer::owned(10, None), false);
        let f16a = alloc_typed_view(&mut heap, buf, ElementKind::Float16, 2, Some(4));
        assert!(call_set(&mut heap, f16a, 0, Value::int32(3)));
        assert!(call_set(&mut heap, f16a, 1, Value::number(1.5)));
        assert!(call_set(&mut heap, f16a, 2, Value::number(-0.0)));
        assert!(call_set(&mut heap, f16a, 3, Value::number(f64::NAN)));
        assert_eq!(call_get(&heap, f16a, 0), Some(Value::int32(3)));
        assert_eq!(call_get(&heap, f16a, 1), Some(Value::number(1.5)));
        assert_eq!(call_get(&heap, f16a, 2), Some(Value::number(-0.0)));
        assert!(call_get(&heap, f16a, 3).unwrap().as_f64().unwrap().is_nan());

        // Float32 (int32 + double + boxed-range NaN canonicalization)
        let buf = alloc_buffer_obj(&mut heap, Buffer::owned(16, None), false);
        let f32a = alloc_typed_view(&mut heap, buf, ElementKind::Float32, 4, Some(3));
        let u32view = alloc_typed_view(&mut heap, buf, ElementKind::Uint32, 4, Some(3));
        assert!(call_set(&mut heap, f32a, 0, Value::int32(-7)));
        assert!(call_set(&mut heap, f32a, 1, Value::number(0.25)));
        // 0xFFE0_0000 widens to f64 0xFFFC_0000_0000_0000 (boxed String tag range).
        assert!(call_set(
            &mut heap,
            u32view,
            2,
            Value::number(f64::from(0xFFE0_0000u32))
        ));
        assert_eq!(call_get(&heap, f32a, 0), Some(Value::number(-7.0)));
        assert_eq!(call_get(&heap, f32a, 1), Some(Value::number(0.25)));
        let nan32 = call_get(&heap, f32a, 2).unwrap();
        assert_eq!(nan32.bits(), CANONICAL_NAN);

        // Float64 (int32 + double + -0.0 + boxed-range NaN canonicalization)
        let buf = alloc_buffer_obj(&mut heap, Buffer::owned(32, None), false);
        let f64a = alloc_typed_view(&mut heap, buf, ElementKind::Float64, 8, Some(3));
        assert!(call_set(&mut heap, f64a, 0, Value::int32(42)));
        assert!(call_set(&mut heap, f64a, 1, Value::number(-0.0)));
        buffer_mut(&mut heap, buf).write(24, &0xFFFB_0000_0000_0001u64.to_le_bytes());
        assert_eq!(call_get(&heap, f64a, 0), Some(Value::number(42.0)));
        assert_eq!(
            call_get(&heap, f64a, 1).unwrap().bits(),
            (-0.0f64).to_bits()
        );
        let nan64 = call_get(&heap, f64a, 2).unwrap();
        assert_eq!(nan64.bits(), CANONICAL_NAN);
    }

    fn resize_test_buffer(heap: &mut Heap, buffer_id: ObjectId, len: usize) {
        let old = buffer(heap, buffer_id).owned_bytes();
        let bytes = buffer_mut(heap, buffer_id).owned_slice_mut().unwrap();
        bytes.resize(len, 0);
        let new = bytes.capacity();
        heap.payloads.resize_buffer(old, new);
    }

    fn detach_test_buffer(heap: &mut Heap, buffer_id: ObjectId) {
        let old = buffer(heap, buffer_id).owned_bytes();
        let buf = buffer_mut(heap, buffer_id);
        buf.store = Store::Owned(Vec::new());
        buf.detached = true;
        heap.payloads.resize_buffer(old, 0);
    }

    #[test]
    fn resizable_fixed_and_tracking_views_hit_fast_paths_and_respect_bounds() {
        let mut heap = Heap::new(crate::HeapLimits::default());
        let resizable = alloc_buffer_obj(&mut heap, Buffer::owned(20, Some(32)), false);
        let res_fixed = alloc_typed_view(&mut heap, resizable, ElementKind::Int32, 0, Some(4));
        let res_track = alloc_typed_view(&mut heap, resizable, ElementKind::Int32, 0, None);
        let res_offset_fixed =
            alloc_typed_view(&mut heap, resizable, ElementKind::Int32, 4, Some(3));
        let res_offset_track = alloc_typed_view(&mut heap, resizable, ElementKind::Int32, 8, None);

        // Valid indices hit directly and write back across both fixed and tracking views.
        assert!(call_set(&mut heap, res_fixed, 0, Value::int32(111)));
        assert!(call_set(&mut heap, res_fixed, 3, Value::int32(444)));
        assert!(call_set(&mut heap, res_track, 4, Value::int32(555)));
        assert_eq!(call_get(&heap, res_fixed, 0), Some(Value::int32(111)));
        assert_eq!(call_get(&heap, res_track, 0), Some(Value::int32(111)));
        assert_eq!(
            call_get(&heap, res_offset_fixed, 2),
            Some(Value::int32(444))
        );
        assert_eq!(
            call_get(&heap, res_offset_track, 2),
            Some(Value::int32(555))
        );

        // OOB on fixed-length view does not overwrite element 4 of the backing buffer.
        assert_eq!(call_get(&heap, res_fixed, 4), None);
        assert!(call_set(&mut heap, res_fixed, 4, Value::int32(999)));
        assert_eq!(call_get(&heap, res_track, 4), Some(Value::int32(555)));
        assert_eq!(call_get(&heap, res_track, 5), None);
        assert!(call_set(&mut heap, res_track, 5, Value::int32(888)));

        // Shrink to 8 bytes: fixed-length views spanning bytes 0..16 and 4..16 are
        // invalidated as a whole (even index 0), while tracking view at offset 0 shrinks to 2
        // and tracking view at offset 8 shrinks to 0.
        resize_test_buffer(&mut heap, resizable, 8);
        assert_eq!(call_get(&heap, res_fixed, 0), None);
        assert_eq!(call_get(&heap, res_offset_fixed, 0), None);
        assert!(call_set(&mut heap, res_fixed, 0, Value::int32(777)));
        assert!(call_set(&mut heap, res_offset_fixed, 0, Value::int32(666)));
        assert_eq!(call_get(&heap, res_track, 0), Some(Value::int32(111)));
        assert_eq!(call_get(&heap, res_track, 1), Some(Value::int32(0)));
        assert_eq!(call_get(&heap, res_track, 2), None);
        assert_eq!(call_get(&heap, res_offset_track, 0), None);
        assert!(call_set(&mut heap, res_offset_track, 0, Value::int32(333)));

        // Shrink below byte_offset=8 (to 4 bytes): offset tracking view stays OOB without panic.
        resize_test_buffer(&mut heap, resizable, 4);
        assert_eq!(call_get(&heap, res_offset_track, 0), None);
        assert!(call_set(&mut heap, res_offset_track, 0, Value::int32(222)));
        assert_eq!(call_get(&heap, res_track, 0), Some(Value::int32(111)));
        assert_eq!(call_get(&heap, res_track, 1), None);

        // Grow to 24 bytes: fixed views become valid again with element 0 intact, and tracking
        // views expand to cover the newly grown elements.
        resize_test_buffer(&mut heap, resizable, 24);
        assert_eq!(call_get(&heap, res_fixed, 0), Some(Value::int32(111)));
        assert_eq!(call_get(&heap, res_offset_fixed, 0), Some(Value::int32(0)));
        assert!(call_set(&mut heap, res_track, 5, Value::int32(606)));
        assert_eq!(
            call_get(&heap, res_offset_track, 3),
            Some(Value::int32(606))
        );

        // Non-number values and BigInt views on resizable buffers still fall back to slow path.
        assert!(!call_set(&mut heap, res_fixed, 0, Value::UNDEFINED));
        assert!(!call_set(&mut heap, res_track, 0, Value::UNDEFINED));
        let res_big = alloc_typed_view(&mut heap, resizable, ElementKind::BigInt64, 0, None);
        assert_eq!(call_get(&heap, res_big, 0), None);
        assert!(!call_set(&mut heap, res_big, 0, Value::int32(1)));

        // Detach resizable buffer: reads return None, numeric writes drop silently,
        // non-number and BigInt writes still fall back.
        detach_test_buffer(&mut heap, resizable);
        assert_eq!(call_get(&heap, res_fixed, 0), None);
        assert_eq!(call_get(&heap, res_track, 0), None);
        assert!(call_set(&mut heap, res_fixed, 0, Value::int32(1)));
        assert!(call_set(&mut heap, res_track, 0, Value::int32(1)));
        assert!(!call_set(&mut heap, res_fixed, 0, Value::UNDEFINED));
        assert!(!call_set(&mut heap, res_track, 0, Value::UNDEFINED));
        assert!(!call_set(&mut heap, res_big, 0, Value::int32(1)));
    }

    #[test]
    fn fallback_paths_reject_shared_static_bigint_non_numbers_and_detached() {
        static ASSET: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let mut heap = Heap::new(crate::HeapLimits::default());

        // SharedArrayBuffer (fixed and growable): both fast_get and fast_set fall back.
        for shared_buf in [Buffer::shared(16, None), Buffer::shared(16, Some(32))] {
            let shared = alloc_buffer_obj(&mut heap, shared_buf, true);
            let shared_view = alloc_typed_view(&mut heap, shared, ElementKind::Int32, 0, Some(4));
            assert_eq!(call_get(&heap, shared_view, 0), None);
            assert!(!call_set(&mut heap, shared_view, 0, Value::int32(1)));
            assert!(!call_set(&mut heap, shared_view, 4, Value::int32(1)));
        }

        // Static copy-on-write buffer: fast_get reads without copying; fast_set falls back.
        let static_buf = alloc_buffer_obj(
            &mut heap,
            Buffer {
                store: Store::Static(&ASSET),
                detached: false,
                max: None,
            },
            false,
        );
        let static_view = alloc_typed_view(&mut heap, static_buf, ElementKind::Uint8, 0, Some(16));
        assert_eq!(call_get(&heap, static_view, 0), Some(Value::int32(1)));
        assert_eq!(call_get(&heap, static_view, 15), Some(Value::int32(16)));
        assert_eq!(call_get(&heap, static_view, 16), None);
        assert!(!call_set(&mut heap, static_view, 0, Value::int32(99)));
        assert!(!call_set(&mut heap, static_view, 16, Value::int32(99)));
        assert!(buffer(&heap, static_buf).static_bytes().is_some());

        // BigInt64 / BigUint64: fast_get and fast_set both fall back even for OOB/detached.
        let owned = alloc_buffer_obj(&mut heap, Buffer::owned(16, None), false);
        for kind in [ElementKind::BigInt64, ElementKind::BigUint64] {
            let big = alloc_typed_view(&mut heap, owned, kind, 0, Some(2));
            assert_eq!(call_get(&heap, big, 0), None);
            assert!(!call_set(&mut heap, big, 0, Value::int32(1)));
            assert!(!call_set(&mut heap, big, 9, Value::int32(1)));
        }

        // Non-number values fall back in fast_set even when out-of-bounds or detached.
        let fixed = alloc_typed_view(&mut heap, owned, ElementKind::Int32, 0, Some(4));
        for non_num in [
            Value::UNDEFINED,
            Value::NULL,
            Value::TRUE,
            Value::object(owned),
        ] {
            assert!(!call_set(&mut heap, fixed, 0, non_num));
            assert!(!call_set(&mut heap, fixed, 9, non_num));
        }

        // Detached fixed-length buffer: fast_get returns None; fast_set drops numeric writes
        // and still falls back for non-numbers and BigInt views.
        let big = alloc_typed_view(&mut heap, owned, ElementKind::BigInt64, 0, Some(2));
        {
            let buf = buffer_mut(&mut heap, owned);
            buf.store = Store::Owned(Vec::new());
            buf.detached = true;
        }
        assert_eq!(call_get(&heap, fixed, 0), None);
        assert!(call_set(&mut heap, fixed, 0, Value::int32(7)));
        assert!(!call_set(&mut heap, fixed, 0, Value::UNDEFINED));
        assert!(!call_set(&mut heap, big, 0, Value::int32(7)));
    }
}
