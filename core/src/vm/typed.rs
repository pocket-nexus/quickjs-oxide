//! Typed-array elements: the integer-indexed exotic object's element reads and
//! writes, the element conversions, and the loop's inline paths.

use alloc::vec::Vec;

use super::{Cx, Throw, error, number, ops};
use crate::heap::Heap;
use crate::heap::arena::Arena;
use crate::heap::buffer::{Buffer, ElementKind, View};
use crate::heap::object::{Internal, InternalData};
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
    view.length().is_some() && (buffer.max().is_none() || buffer.is_shared())
}

/// Refreshes a `TypedArray` view's inline direct-pointer cache against the
/// current `heap.buffer_epoch` if it is stale.
#[inline]
pub(crate) fn refresh_view_cache(heap: &mut Heap, object: ObjectId) {
    let epoch = heap.buffer_epoch;
    let payload = heap.objects.get(object.index()).payload;
    let internal = heap.payloads.internals.get(payload);
    let InternalData::View(view) = internal.data else {
        return;
    };
    if view.cache_epoch() == epoch || view.length().is_none() {
        return;
    }
    let Some(store) = internal.slots[0].as_object() else {
        return;
    };
    let buf_payload = heap.objects.get(store.index()).payload;
    let mut refreshed = view;
    if let InternalData::Buffer(buf) = &heap.payloads.internals.get(buf_payload).data {
        refreshed.refresh_cache(buf_payload, buf, epoch);
    }
    heap.payloads.internals.get_mut(payload).data = InternalData::View(refreshed);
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
    refresh_view_cache(cx.heap, object);
    let Some(position) = valid_index(cx.heap, object, index) else {
        return Ok(None);
    };
    let (view, store) = view(cx.heap, object);
    let size = view.kind.size();
    let mut bytes = [0u8; 8];
    buffer(cx.heap, store).read(view.byte_offset() + position * size, &mut bytes[..size]);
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
    refresh_view_cache(cx.heap, object);
    let (view, store) = view(cx.heap, object);
    if buffer(cx.heap, store).is_immutable() {
        return Err(super::error::type_error(cx, "ArrayBuffer is immutable"));
    }
    let bytes = convert(cx, view.kind, value)?;
    write_converted(cx.heap, object, index, &bytes);
    Ok(())
}

/// Writes already converted bytes if `index` is valid.
pub(crate) fn write_converted(heap: &mut Heap, object: ObjectId, index: f64, bytes: &[u8; 8]) {
    let Some(position) = valid_index(heap, object, index) else {
        return;
    };
    let (view, store) = view(heap, object);
    let size = view.kind.size();
    buffer_mut(heap, store).write(view.byte_offset() + position * size, &bytes[..size]);
}

// ---- the loop's inline paths ----

#[inline(never)]
fn fast_get_cold(kind: ElementKind, bytes: &[u8], byte_offset: usize, idx: usize) -> Option<Value> {
    Some(match kind {
        ElementKind::Int8 => Value::int32(i32::from(*bytes.get(byte_offset + idx)? as i8)),
        ElementKind::Uint16 => {
            let at = byte_offset + (idx << 1);
            let s = bytes.get(at..at + 2)?;
            Value::int32(i32::from(u16::from_le_bytes([s[0], s[1]])))
        }
        ElementKind::Int16 => {
            let at = byte_offset + (idx << 1);
            let s = bytes.get(at..at + 2)?;
            Value::int32(i32::from(i16::from_le_bytes([s[0], s[1]])))
        }
        ElementKind::Uint32 => {
            let at = byte_offset + (idx << 2);
            let s = bytes.get(at..at + 4)?;
            number::number(f64::from(u32::from_le_bytes([s[0], s[1], s[2], s[3]])))
        }
        ElementKind::Float16 => {
            let at = byte_offset + (idx << 1);
            let s = bytes.get(at..at + 2)?;
            number::number(number::from_float16_bits(u16::from_le_bytes([s[0], s[1]])))
        }
        ElementKind::BigInt64 | ElementKind::BigUint64 => return None,
        ElementKind::Float32
        | ElementKind::Float64
        | ElementKind::Int32
        | ElementKind::Uint8
        | ElementKind::Uint8Clamped => unreachable!(),
    })
}

/// `a[i]` for a typed array and a non-negative int32 index: the element, or
/// `None` to take the slow path (BigInt kinds, stale epoch / resizable /
/// detached / shared buffers).
#[inline(always)]
pub(crate) fn fast_get(
    internals: &Arena<Internal>,
    payload: u32,
    buffer_epoch: u32,
    index: u32,
) -> Option<Value> {
    let InternalData::View(view) = &internals.get(payload).data else {
        return None;
    };
    let (buf_payload, byte_offset, len) = view.cached_read(buffer_epoch)?;
    if index >= len {
        return Some(Value::UNDEFINED);
    }
    let InternalData::Buffer(buf) = &internals.get(buf_payload).data else {
        return None;
    };
    let bytes = buf.owned_slice()?;
    let idx = index as usize;
    match view.kind {
        ElementKind::Float32 => {
            let at = byte_offset + (idx << 2);
            let s = bytes.get(at..at + 4)?;
            Some(Value::number(f64::from(f32::from_le_bytes([
                s[0], s[1], s[2], s[3],
            ]))))
        }
        ElementKind::Float64 => {
            let at = byte_offset + (idx << 3);
            let s = bytes.get(at..at + 8)?;
            Some(Value::number(f64::from_le_bytes([
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
            ])))
        }
        ElementKind::Int32 => {
            let at = byte_offset + (idx << 2);
            let s = bytes.get(at..at + 4)?;
            Some(Value::int32(i32::from_le_bytes([s[0], s[1], s[2], s[3]])))
        }
        ElementKind::Uint8 | ElementKind::Uint8Clamped => {
            Some(Value::int32(i32::from(*bytes.get(byte_offset + idx)?)))
        }
        kind => fast_get_cold(kind, bytes, byte_offset, idx),
    }
}

#[inline(never)]
pub(crate) fn fast_get_outline(
    internals: &Arena<Internal>,
    payload: u32,
    buffer_epoch: u32,
    index: u32,
) -> Option<Value> {
    fast_get(internals, payload, buffer_epoch, index)
}

#[inline(never)]
fn fast_set_cold(
    kind: ElementKind,
    bytes: &mut [u8],
    byte_offset: usize,
    idx: usize,
    value: Value,
    number: f64,
) -> bool {
    match kind {
        ElementKind::Uint8Clamped => {
            let Some(dst) = bytes.get_mut(byte_offset + idx) else {
                return false;
            };
            *dst = uint8_clamp(number);
        }
        ElementKind::Int16 | ElementKind::Uint16 => {
            let at = byte_offset + (idx << 1);
            let Some(dst) = bytes.get_mut(at..at + 2) else {
                return false;
            };
            let short = value.as_int32().unwrap_or_else(|| number::to_int32(number)) as u16;
            dst.copy_from_slice(&short.to_le_bytes());
        }
        ElementKind::Float16 => {
            let at = byte_offset + (idx << 1);
            let Some(dst) = bytes.get_mut(at..at + 2) else {
                return false;
            };
            dst.copy_from_slice(&number::to_float16_bits(number).to_le_bytes());
        }
        _ => return false,
    }
    true
}

/// `a[i] = v` for a typed array, an int32 index and a number: whether it
/// was done (otherwise the slow path converts and writes).
#[inline(always)]
pub(crate) fn fast_set(
    internals: &mut Arena<Internal>,
    payload: u32,
    buffer_epoch: u32,
    index: u32,
    value: Value,
) -> bool {
    let Some(number) = value.as_f64() else {
        return false;
    };
    let InternalData::View(view) = internals.get(payload).data else {
        return false;
    };
    if view.kind.is_bigint() {
        return false;
    }
    let Some((buf_payload, byte_offset, len)) = view.cached_write(buffer_epoch) else {
        return false;
    };
    if index >= len {
        // Out-of-bounds write after `ToNumber` (which a number already is) is a no-op.
        return true;
    }
    let InternalData::Buffer(buf) = &mut internals.get_mut(buf_payload).data else {
        return false;
    };
    let Some(bytes) = buf.owned_slice_mut() else {
        return false;
    };
    let idx = index as usize;
    match view.kind {
        ElementKind::Float32 => {
            let at = byte_offset + (idx << 2);
            let Some(dst) = bytes.get_mut(at..at + 4) else {
                return false;
            };
            dst.copy_from_slice(&(number as f32).to_le_bytes());
            true
        }
        ElementKind::Float64 => {
            let at = byte_offset + (idx << 3);
            let Some(dst) = bytes.get_mut(at..at + 8) else {
                return false;
            };
            dst.copy_from_slice(&number.to_le_bytes());
            true
        }
        ElementKind::Int32 | ElementKind::Uint32 => {
            let at = byte_offset + (idx << 2);
            let Some(dst) = bytes.get_mut(at..at + 4) else {
                return false;
            };
            let int = value.as_int32().unwrap_or_else(|| number::to_int32(number));
            dst.copy_from_slice(&int.to_le_bytes());
            true
        }
        ElementKind::Uint8 | ElementKind::Int8 => {
            let Some(dst) = bytes.get_mut(byte_offset + idx) else {
                return false;
            };
            *dst = match value.as_int32() {
                Some(int) => int as u8,
                None => number::to_int32(number) as u8,
            };
            true
        }
        kind => fast_set_cold(kind, bytes, byte_offset, idx, value, number),
    }
}

/// `a[i]` for a typed array and a non-negative `i32` index, returning unboxed
/// `f32` bits in `Value::int32(...)` with zero `f64` conversion on `Float32Array`
/// and integer typed arrays (`None` defers to the slow path).
#[cfg(feature = "f32")]
#[inline(never)]
pub(crate) fn fast_get_f32_bits(
    internals: &Arena<Internal>,
    payload: u32,
    buffer_epoch: u32,
    index: u32,
) -> Option<Value> {
    let InternalData::View(view) = &internals.get(payload).data else {
        return None;
    };
    let (buf_payload, byte_offset, len) = view.cached_read(buffer_epoch)?;
    if index >= len {
        return None;
    }
    let InternalData::Buffer(buf) = &internals.get(buf_payload).data else {
        unreachable!("a buffer");
    };
    let bytes = buf.owned_slice()?;
    let idx = index as usize;
    let bits: u32 = match view.kind {
        ElementKind::Float32 => {
            let at = byte_offset + (idx << 2);
            let b: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
            u32::from_le_bytes(b)
        }
        ElementKind::Int8 => f32::from(*bytes.get(byte_offset + idx)? as i8).to_bits(),
        ElementKind::Uint8 | ElementKind::Uint8Clamped => {
            f32::from(*bytes.get(byte_offset + idx)?).to_bits()
        }
        ElementKind::Int16 => {
            let at = byte_offset + (idx << 1);
            let b: [u8; 2] = bytes.get(at..at + 2)?.try_into().ok()?;
            f32::from(i16::from_le_bytes(b)).to_bits()
        }
        ElementKind::Uint16 => {
            let at = byte_offset + (idx << 1);
            let b: [u8; 2] = bytes.get(at..at + 2)?.try_into().ok()?;
            f32::from(u16::from_le_bytes(b)).to_bits()
        }
        ElementKind::Int32 => {
            let at = byte_offset + (idx << 2);
            let b: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
            (i32::from_le_bytes(b) as f32).to_bits()
        }
        ElementKind::Uint32 => {
            let at = byte_offset + (idx << 2);
            let b: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
            (u32::from_le_bytes(b) as f32).to_bits()
        }
        ElementKind::Float64
        | ElementKind::Float16
        | ElementKind::BigInt64
        | ElementKind::BigUint64 => return None,
    };
    Some(Value::int32(bits as i32))
}

/// `a[i] = from_f32_bits(raw_bits)` for a typed array and a non-negative `i32`
/// index, writing raw 32-bit IEEE-754 bytes directly on `Float32Array` with
/// zero `f64` conversion.
#[cfg(feature = "f32")]
#[inline(never)]
pub(crate) fn fast_set_f32_bits(
    internals: &mut Arena<Internal>,
    payload: u32,
    buffer_epoch: u32,
    index: u32,
    raw_bits: u32,
) -> bool {
    let InternalData::View(view) = internals.get(payload).data else {
        return false;
    };
    if view.kind.is_bigint() {
        return false;
    }
    let Some((buf_payload, byte_offset, len)) = view.cached_write(buffer_epoch) else {
        return false;
    };
    if index >= len {
        return true;
    }
    let InternalData::Buffer(buf) = &mut internals.get_mut(buf_payload).data else {
        unreachable!("a buffer");
    };
    let Some(bytes) = buf.owned_slice_mut() else {
        return false;
    };
    let idx = index as usize;
    match view.kind {
        ElementKind::Float32 => {
            let at = byte_offset + (idx << 2);
            let Some(dst) = bytes.get_mut(at..at + 4) else {
                return false;
            };
            dst.copy_from_slice(&raw_bits.to_le_bytes());
        }
        ElementKind::Int32 | ElementKind::Uint32 => {
            let at = byte_offset + (idx << 2);
            let Some(dst) = bytes.get_mut(at..at + 4) else {
                return false;
            };
            let int = crate::float::f32_to_int32(f32::from_bits(raw_bits));
            dst.copy_from_slice(&int.to_le_bytes());
        }
        ElementKind::Uint8 | ElementKind::Int8 => {
            let Some(dst) = bytes.get_mut(byte_offset + idx) else {
                return false;
            };
            *dst = crate::float::f32_to_int32(f32::from_bits(raw_bits)) as u8;
        }
        ElementKind::Int16 | ElementKind::Uint16 => {
            let at = byte_offset + (idx << 1);
            let Some(dst) = bytes.get_mut(at..at + 2) else {
                return false;
            };
            let short = crate::float::f32_to_int32(f32::from_bits(raw_bits)) as u16;
            dst.copy_from_slice(&short.to_le_bytes());
        }
        _ => return false,
    }
    true
}
