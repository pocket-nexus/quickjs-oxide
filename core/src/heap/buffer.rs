//! Array buffer storage and typed-array views.
//!
//! An `ArrayBuffer` owns its bytes; a `SharedArrayBuffer`'s bytes are an
//! `Arc` of atomic bytes, allocated at the maximum length for a growable
//! one, so agents on other threads share them in safe Rust and `Atomics`
//! operates on them directly. A typed array or `DataView` is a [`View`]
//! over a buffer object held in its internal slot 0.

use alloc::sync::Arc;
use alloc::{boxed::Box, vec, vec::Vec};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

/// The bytes of a shared buffer, which other agents may hold too.
#[derive(Debug)]
pub struct SharedBytes {
    bytes: Box<[AtomicU8]>,
    len: AtomicUsize,
}

impl SharedBytes {
    pub fn new(len: usize, capacity: usize) -> Arc<SharedBytes> {
        Arc::new(SharedBytes {
            bytes: (0..capacity.max(len)).map(|_| AtomicU8::new(0)).collect(),
            len: AtomicUsize::new(len),
        })
    }

    pub fn len(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.bytes.len()
    }

    /// Grows to `len` (at most the capacity); false if another agent made
    /// it longer meanwhile or `len` is shorter.
    pub fn grow(&self, len: usize) -> bool {
        let current = self.len();
        len >= current
            && len <= self.capacity()
            && self
                .len
                .compare_exchange(current, len, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }

    pub fn byte(&self, index: usize) -> &AtomicU8 {
        &self.bytes[index]
    }
}

/// Where a buffer's bytes are.
#[derive(Debug)]
pub enum Store {
    Owned(Vec<u8>),
    Shared(Arc<SharedBytes>),
    /// Immutable zero-copy slice (e.g. XIP Flash asset pack).
    Static(&'static [u8]),
}

/// An `ArrayBuffer` or `SharedArrayBuffer` record, stored inline in
/// `InternalData::Buffer` to avoid a `Box<Buffer>` heap indirection on every
/// `TypedArray` access.
#[derive(Debug)]
pub struct Buffer {
    pub store: Store,
    pub detached: bool,
    /// `maxByteLength` of a resizable or growable buffer (`u32::MAX` = none).
    raw_max: u32,
}

impl Buffer {
    #[inline]
    pub fn new(store: Store, detached: bool, max: Option<usize>) -> Buffer {
        let raw_max = match max {
            Some(m) => {
                debug_assert!(m <= MAX_BUFFER_LENGTH);
                m as u32
            }
            None => u32::MAX,
        };
        Buffer {
            store,
            detached,
            raw_max,
        }
    }

    #[inline]
    pub fn max(&self) -> Option<usize> {
        (self.raw_max != u32::MAX).then_some(self.raw_max as usize)
    }

    pub fn owned(len: usize, max: Option<usize>) -> Buffer {
        Buffer::new(Store::Owned(vec![0; len]), false, max)
    }

    pub fn from_static(bytes: &'static [u8]) -> Buffer {
        Buffer::new(Store::Static(bytes), false, None)
    }

    pub fn shared(len: usize, max: Option<usize>) -> Buffer {
        Buffer::new(
            Store::Shared(SharedBytes::new(len, max.unwrap_or(len))),
            false,
            max,
        )
    }

    pub fn is_shared(&self) -> bool {
        matches!(self.store, Store::Shared(_))
    }

    pub fn is_immutable(&self) -> bool {
        matches!(self.store, Store::Static(_))
    }

    pub fn len(&self) -> usize {
        match &self.store {
            Store::Owned(bytes) => bytes.len(),
            Store::Shared(shared) => shared.len(),
            Store::Static(bytes) => bytes.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn owned_bytes(&self) -> usize {
        match &self.store {
            Store::Owned(bytes) => bytes.capacity(),
            Store::Shared(shared) => shared.capacity(),
            Store::Static(_) => 0,
        }
    }

    /// Copies `out.len()` bytes from `offset`.
    #[inline]
    pub fn read(&self, offset: usize, out: &mut [u8]) {
        if out.is_empty() {
            return;
        }
        match &self.store {
            Store::Owned(bytes) => out.copy_from_slice(&bytes[offset..offset + out.len()]),
            Store::Static(bytes) => out.copy_from_slice(&bytes[offset..offset + out.len()]),
            Store::Shared(shared) => {
                for (index, byte) in out.iter_mut().enumerate() {
                    *byte = shared.byte(offset + index).load(Ordering::Relaxed);
                }
            }
        }
    }

    /// Writes `data` at `offset`.
    #[inline]
    pub fn write(&mut self, offset: usize, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match &mut self.store {
            Store::Owned(bytes) => bytes[offset..offset + data.len()].copy_from_slice(data),
            Store::Static(_) => {}
            Store::Shared(shared) => {
                for (index, byte) in data.iter().enumerate() {
                    shared.byte(offset + index).store(*byte, Ordering::Relaxed);
                }
            }
        }
    }

    /// Copies `len` bytes within the buffer (`memmove`).
    pub fn copy_within(&mut self, from: usize, to: usize, len: usize) {
        if len == 0 {
            return;
        }
        match &mut self.store {
            Store::Owned(bytes) => bytes.copy_within(from..from + len, to),
            Store::Static(_) => {}
            Store::Shared(_) => {
                let mut temporary = vec![0; len];
                self.read(from, &mut temporary);
                self.write(to, &temporary);
            }
        }
    }

    /// The contiguous readable bytes, for bulk work (`None` for a shared buffer).
    #[inline(always)]
    pub fn owned_slice(&self) -> Option<&[u8]> {
        match &self.store {
            Store::Owned(bytes) => Some(bytes),
            Store::Static(bytes) => Some(bytes),
            Store::Shared(_) => None,
        }
    }

    #[inline(always)]
    pub fn owned_slice_mut(&mut self) -> Option<&mut Vec<u8>> {
        match &mut self.store {
            Store::Owned(bytes) => Some(bytes),
            Store::Static(_) | Store::Shared(_) => None,
        }
    }

    /// Resizes an owned buffer's storage. Callers MUST bump `Heap::buffer_epoch`
    /// beforehand.
    pub fn resize_owned(&mut self, new_len: usize) {
        if let Store::Owned(bytes) = &mut self.store {
            bytes.resize(new_len, 0);
        }
    }

    /// The bytes as a copy, for any store.
    pub fn to_vec(&self, offset: usize, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        self.read(offset, &mut out);
        out
    }
}

/// A typed array's element type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ElementKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float16,
    Float32,
    Float64,
    BigInt64,
    BigUint64,
}

impl ElementKind {
    pub const ALL: [ElementKind; 12] = [
        ElementKind::Int8,
        ElementKind::Uint8,
        ElementKind::Uint8Clamped,
        ElementKind::Int16,
        ElementKind::Uint16,
        ElementKind::Int32,
        ElementKind::Uint32,
        ElementKind::Float16,
        ElementKind::Float32,
        ElementKind::Float64,
        ElementKind::BigInt64,
        ElementKind::BigUint64,
    ];

    #[inline]
    pub const fn size(self) -> usize {
        match self {
            ElementKind::Int8 | ElementKind::Uint8 | ElementKind::Uint8Clamped => 1,
            ElementKind::Int16 | ElementKind::Uint16 | ElementKind::Float16 => 2,
            ElementKind::Int32 | ElementKind::Uint32 | ElementKind::Float32 => 4,
            ElementKind::Float64 | ElementKind::BigInt64 | ElementKind::BigUint64 => 8,
        }
    }

    #[inline]
    pub const fn is_bigint(self) -> bool {
        matches!(self, ElementKind::BigInt64 | ElementKind::BigUint64)
    }

    pub const fn name(self) -> &'static str {
        match self {
            ElementKind::Int8 => "Int8Array",
            ElementKind::Uint8 => "Uint8Array",
            ElementKind::Uint8Clamped => "Uint8ClampedArray",
            ElementKind::Int16 => "Int16Array",
            ElementKind::Uint16 => "Uint16Array",
            ElementKind::Int32 => "Int32Array",
            ElementKind::Uint32 => "Uint32Array",
            ElementKind::Float16 => "Float16Array",
            ElementKind::Float32 => "Float32Array",
            ElementKind::Float64 => "Float64Array",
            ElementKind::BigInt64 => "BigInt64Array",
            ElementKind::BigUint64 => "BigUint64Array",
        }
    }

    pub fn from_index(index: u8) -> ElementKind {
        ElementKind::ALL[index as usize]
    }
}

/// Sentinel for `View::raw_length` indicating a length-tracking view over a
/// resizable or growable buffer (`length() == None`).
pub const VIEW_LEN_AUTO: u32 = u32::MAX;

/// A typed array's or a `DataView`'s window on its buffer, together with an
/// inline 100%-safe cache of its backing `Buffer` arena index (`buf_payload`)
/// validated against `Heap::buffer_epoch`.
///
/// Fits in 20 bytes on both 64-bit and 32-bit targets (smaller than the
/// previous 24-byte `View`), eliminating `slots[0]` `Vec<Value>`, `objects[buf_id]`,
/// `Box<Buffer>`, and `current_length()` overhead on every hot element access.
#[derive(Clone, Copy, Debug)]
pub struct View {
    buf_payload: u32,
    cache_epoch: u32,
    byte_offset: u32,
    raw_length: u32,
    pub kind: ElementKind,
    cache_writable: bool,
}

const _: () = assert!(core::mem::size_of::<View>() <= 20);

impl View {
    #[inline]
    pub fn new(kind: ElementKind, byte_offset: usize, length: Option<usize>) -> Self {
        debug_assert!(byte_offset <= MAX_BUFFER_LENGTH);
        let raw_length = match length {
            Some(len) => {
                debug_assert!(len < VIEW_LEN_AUTO as usize);
                len as u32
            }
            None => VIEW_LEN_AUTO,
        };
        Self {
            buf_payload: u32::MAX,
            cache_epoch: 0,
            byte_offset: byte_offset as u32,
            raw_length,
            kind,
            cache_writable: false,
        }
    }

    #[inline]
    pub fn new_cached(
        kind: ElementKind,
        byte_offset: usize,
        length: Option<usize>,
        buf_payload: u32,
        buffer: &Buffer,
        buffer_epoch: u32,
    ) -> Self {
        let mut view = Self::new(kind, byte_offset, length);
        view.refresh_cache(buf_payload, buffer, buffer_epoch);
        view
    }

    #[inline(always)]
    pub fn byte_offset(&self) -> usize {
        self.byte_offset as usize
    }

    #[inline(always)]
    pub fn length(&self) -> Option<usize> {
        (self.raw_length != VIEW_LEN_AUTO).then_some(self.raw_length as usize)
    }

    #[inline(always)]
    pub fn cache_epoch(&self) -> u32 {
        self.cache_epoch
    }

    #[inline]
    pub fn invalidate_cache(&mut self) {
        self.buf_payload = u32::MAX;
        self.cache_epoch = 0;
        self.cache_writable = false;
    }

    /// Populates the inline fast-path cache when this is a fixed-length view
    /// over an attached, contiguous (`Owned` or `Static`) buffer whose byte
    /// range fits within `buffer.len()`.
    #[inline]
    pub fn refresh_cache(&mut self, buf_payload: u32, buffer: &Buffer, buffer_epoch: u32) {
        if buffer_epoch == 0 || buffer.detached || self.raw_length == VIEW_LEN_AUTO {
            self.invalidate_cache();
            return;
        }
        let elem_size = self.kind.size();
        let Some(byte_len) = (self.raw_length as usize).checked_mul(elem_size) else {
            self.invalidate_cache();
            return;
        };
        let Some(end) = (self.byte_offset as usize).checked_add(byte_len) else {
            self.invalidate_cache();
            return;
        };
        if end > buffer.len() {
            self.invalidate_cache();
            return;
        }
        let writable = match &buffer.store {
            Store::Owned(_) => true,
            Store::Static(_) => false,
            Store::Shared(_) => {
                self.invalidate_cache();
                return;
            }
        };
        self.buf_payload = buf_payload;
        self.cache_epoch = buffer_epoch;
        self.cache_writable = writable;
    }

    /// Returns `(buf_payload, byte_offset, element_len)` iff the cache matches
    /// `buffer_epoch` (guaranteed non-zero on every live `Heap`).
    #[inline(always)]
    pub fn cached_read(&self, buffer_epoch: u32) -> Option<(u32, usize, u32)> {
        if self.cache_epoch == buffer_epoch {
            Some((self.buf_payload, self.byte_offset as usize, self.raw_length))
        } else {
            None
        }
    }

    /// Returns `(buf_payload, byte_offset, element_len)` iff the cache matches
    /// `buffer_epoch` and the backing buffer is mutable (`Store::Owned`).
    #[inline(always)]
    pub fn cached_write(&self, buffer_epoch: u32) -> Option<(u32, usize, u32)> {
        if self.cache_epoch == buffer_epoch && self.cache_writable {
            Some((self.buf_payload, self.byte_offset as usize, self.raw_length))
        } else {
            None
        }
    }

    /// The current length in elements, or `None` when the view is out of
    /// bounds of a buffer `buffer_len` bytes long (or detached).
    #[inline]
    pub fn current_length(
        &self,
        buffer_len: usize,
        detached: bool,
        element: usize,
    ) -> Option<usize> {
        let off = self.byte_offset as usize;
        if detached || off > buffer_len {
            return None;
        }
        match self.length() {
            Some(length) => (off + length * element <= buffer_len).then_some(length),
            None => Some((buffer_len - off) / element),
        }
    }
}

/// QuickJS's limit on a buffer's length (`INT32_MAX`).
pub const MAX_BUFFER_LENGTH: usize = i32::MAX as usize;

impl super::Heap {
    /// Charges `extra` bytes about to be allocated outside the arenas to the
    /// trigger; `keep` survives the safepoint.
    pub(crate) fn charge(
        &mut self,
        extra: usize,
        keep: &[crate::value::Value],
    ) -> Result<(), super::HeapError> {
        self.safepoint(
            &super::Need {
                extra,
                ..Default::default()
            },
            keep,
        )
    }
}
