//! Schema-keyed compact object slabs (`Value` tag `0xFFFF`, [`StructId`]).
//!
//! Each distinct `(prototype, keys, field_types)` schema owns a contiguous
//! byte slab [`PackedSlab`] with zero per-instance `ObjectHeader` and zero
//! power-of-two slot padding:
//! - `PackedFieldType::Number`: 8-byte little-endian `Value` (`is_number()`).
//! - `PackedFieldType::Bool`: 1-byte boolean (`0 = false`, `1 = true`).
//! - `PackedFieldType::Any`: 8-byte little-endian `Value` (any JS value,
//!   including nested `PackedStruct` handles).
//!
//! Physical storage packs all 8-byte fields first and 1-byte `Bool` fields at
//! the tail while preserving logical JavaScript property insertion order in
//! `keys` and `field_offsets`.
//!
//! When dynamic JavaScript performs a schema-breaking mutation (wrong value
//! type for a typed field, adding an extra property, `delete`,
//! `Object.defineProperty`, `Object.freeze`, `setPrototypeOf`, etc.), the
//! individual instance is lazily materialized into an ordinary `ObjectId` in
//! [`PackedStore::inflated`] without changing its `0xFFFF` `Value` bits,
//! preserving `===` identity and `Map`/`Set`/`WeakMap` keys unconditionally.

use alloc::{boxed::Box, vec, vec::Vec};

use super::arena::{
    RC_SATURATED, RC_UNIQUE_LEAF, RC_UNIQUE_PARENT, grown_capacity, has_unique_children_rc,
    is_unique_rc,
};
use super::gc::Room;
use super::hash::FxHashMap;
use crate::value::{ObjectId, StringId, StructId, Value};

const CHECK_LIVE: bool = cfg!(any(debug_assertions, feature = "gc-stress"));

/// Storage class of one field inside a [`PackedSlab`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PackedFieldType {
    /// 8 bytes: any numeric `Value` (`is_number()`, i.e. double or Int32).
    Number = 0,
    /// 1 byte: boolean (`0 = false`, `1 = true`).
    Bool = 1,
    /// 8 bytes: arbitrary JS `Value` (traced by GC and Perceus cascade).
    Any = 2,
}

impl PackedFieldType {
    #[inline(always)]
    pub const fn byte_size(self) -> usize {
        match self {
            PackedFieldType::Number | PackedFieldType::Any => 8,
            PackedFieldType::Bool => 1,
        }
    }

    #[inline(always)]
    pub const fn matches(self, value: Value) -> bool {
        match self {
            PackedFieldType::Number => value.is_number(),
            PackedFieldType::Bool => {
                value.bits() == Value::FALSE.bits() || value.bits() == Value::TRUE.bits()
            }
            PackedFieldType::Any => !value.is_empty(),
        }
    }
}

/// Compile-time descriptor stored on a [`CodeUnit`](crate::bytecode::CodeUnit)
/// for a TypeScript `interface` / `type` / `class` packed struct layout.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PackedSchemaDesc {
    /// Own property name atoms in JavaScript insertion order (`1..=16`).
    pub keys: Box<[StringId]>,
    /// Field storage types in the same order as `keys`.
    pub types: Box<[PackedFieldType]>,
}

#[inline(always)]
fn bit(index: u32) -> (usize, u64) {
    ((index / 64) as usize, 1u64 << (index % 64))
}

/// Compact 8-byte per-field metadata stored contiguously on [`PackedSlab`] so
/// slot reads/writes perform a single slice load instead of chasing 3 arrays.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct PackedFieldMeta {
    pub key: StringId,
    pub offset: u16,
    pub ty: PackedFieldType,
}

const _: () = assert!(size_of::<PackedFieldMeta>() == 8);

/// One schema's contiguous compact instance slab.
pub struct PackedSlab {
    pub(crate) keys: Box<[StringId]>,
    pub(crate) types: Box<[PackedFieldType]>,
    /// Physical byte offset within each instance for logical field `i`.
    pub(crate) field_offsets: Box<[u16]>,
    /// Combined `(key, offset, ty)` table for 1-load slot access.
    pub(crate) fields: Box<[PackedFieldMeta]>,
    /// Physical byte offsets of `PackedFieldType::Any` fields (empty for pure
    /// primitive structs, enabling O(1) GC mark and O(1) Perceus drop).
    pub(crate) any_offsets: Box<[u16]>,
    /// True when every field has [`PackedFieldType::Number`] (8-byte contiguous IEEE-754/Int32).
    pub(crate) all_number: bool,
    pub(crate) prototype: ObjectId,
    /// Compact byte size of one instance (`>= 1`).
    pub(crate) stride: usize,
    data: Vec<u8>,
    live: Vec<u64>,
    marks: Vec<u64>,
    /// 1-byte Perceus side RC table (lazily allocated on first unique instance).
    rc: Vec<u8>,
    rc_active: bool,
    unique_count: u32,
    /// 1-bit inflated bitmap (lazily allocated only when an instance inflates).
    inflated: Vec<u64>,
    inflated_count: usize,
    slot_count: usize,
    live_count: usize,
    free_count: usize,
    cursor: usize,
    #[cfg(feature = "gc-stress")]
    quarantine: Vec<u64>,
}

impl PackedSlab {
    pub fn new(prototype: ObjectId, keys: Box<[StringId]>, types: Box<[PackedFieldType]>) -> Self {
        debug_assert_eq!(keys.len(), types.len());
        let n = keys.len();
        let mut field_offsets = vec![0u16; n];
        let mut any_offsets = Vec::new();
        let mut offset = 0usize;
        // Pack 8-byte fields first, then 1-byte Bool fields at the tail.
        for i in 0..n {
            if types[i].byte_size() == 8 {
                field_offsets[i] = offset as u16;
                if types[i] == PackedFieldType::Any {
                    any_offsets.push(offset as u16);
                }
                offset += 8;
            }
        }
        for i in 0..n {
            if types[i].byte_size() == 1 {
                field_offsets[i] = offset as u16;
                offset += 1;
            }
        }
        let stride = offset.max(1);
        let fields: Box<[PackedFieldMeta]> = (0..n)
            .map(|i| PackedFieldMeta {
                key: keys[i],
                offset: field_offsets[i],
                ty: types[i],
            })
            .collect();
        let all_number = types.iter().all(|&t| t == PackedFieldType::Number);
        PackedSlab {
            keys,
            types,
            field_offsets: field_offsets.into_boxed_slice(),
            fields,
            any_offsets: any_offsets.into_boxed_slice(),
            all_number,
            prototype,
            stride,
            data: Vec::new(),
            live: Vec::new(),
            marks: Vec::new(),
            rc: Vec::new(),
            rc_active: false,
            unique_count: 0,
            inflated: Vec::new(),
            inflated_count: 0,
            slot_count: 0,
            live_count: 0,
            free_count: 0,
            cursor: 0,
            #[cfg(feature = "gc-stress")]
            quarantine: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn field_count(&self) -> usize {
        self.keys.len()
    }

    #[inline(always)]
    pub fn key(&self, field: usize) -> StringId {
        self.keys[field]
    }

    #[inline(always)]
    pub fn field_type(&self, field: usize) -> PackedFieldType {
        self.types[field]
    }

    #[inline(always)]
    pub fn lookup_key(&self, atom: StringId) -> Option<usize> {
        self.keys.iter().position(|&k| k == atom)
    }

    #[inline(always)]
    pub fn has_heap_fields(&self) -> bool {
        !self.any_offsets.is_empty()
    }

    /// True while zero live instances in this slab have been cold-inflated.
    #[inline(always)]
    pub fn is_clean(&self) -> bool {
        self.inflated_count == 0
    }

    #[inline(always)]
    pub fn is_inflated(&self, slot: u32) -> bool {
        self.inflated_count != 0 && self.is_inflated_bit(slot)
    }

    #[cold]
    #[inline(never)]
    fn is_inflated_bit(&self, slot: u32) -> bool {
        let (word, mask) = bit(slot);
        self.inflated.get(word).is_some_and(|w| w & mask != 0)
    }

    #[inline(always)]
    pub fn is_live(&self, slot: u32) -> bool {
        let (word, mask) = bit(slot);
        self.live.get(word).is_some_and(|w| w & mask != 0)
    }

    #[inline(always)]
    fn check(&self, slot: u32) {
        if CHECK_LIVE {
            assert!(self.is_live(slot), "stale packed struct slot {slot}");
        }
    }

    #[inline(always)]
    fn taken(&self, word: usize) -> u64 {
        #[cfg(feature = "gc-stress")]
        return self.live[word] | self.quarantine[word];
        #[cfg(not(feature = "gc-stress"))]
        self.live[word]
    }

    #[inline(always)]
    fn take_free(&mut self) -> u32 {
        let mut word = self.cursor;
        loop {
            let taken = self.taken(word);
            if taken != u64::MAX {
                let low = (!taken).trailing_zeros();
                self.live[word] |= 1 << low;
                self.cursor = word;
                self.free_count -= 1;
                return word as u32 * 64 + low;
            }
            word += 1;
        }
    }

    /// Allocates one slot in this slab (or returns `None` if `MAX_SLOTS` is reached).
    #[inline]
    pub fn alloc(&mut self, initial_rc: u8, room: &mut Room) -> Option<u32> {
        if initial_rc < RC_SATURATED && !self.rc_active {
            self.activate_rc();
        }
        let slot = if self.free_count != 0 {
            let s = self.take_free();
            if self.rc_active {
                self.rc[s as usize] = initial_rc;
            }
            s
        } else {
            if self.slot_count >= StructId::MAX_SLOTS as usize {
                return None;
            }
            self.push_slot(initial_rc, room)
        };
        self.live_count += 1;
        if initial_rc < RC_SATURATED {
            self.unique_count += 1;
        }
        Some(slot)
    }

    #[inline(never)]
    fn push_slot(&mut self, initial_rc: u8, room: &mut Room) -> u32 {
        let slot = self.slot_count as u32;
        let old_cap_slots = self.data.capacity() / self.stride;
        if self.slot_count >= old_cap_slots {
            let before = self.bytes();
            let new_cap = grown_capacity(old_cap_slots, self.slot_count + 1, self.stride)
                .min(StructId::MAX_SLOTS as usize);
            let target_bytes = new_cap * self.stride;
            if target_bytes > self.data.capacity() {
                self.data.reserve_exact(target_bytes - self.data.len());
            }
            let cap_slots = self.data.capacity() / self.stride;
            let words = cap_slots.div_ceil(64);
            if words > self.live.capacity() {
                self.live.reserve_exact(words - self.live.len());
                self.marks.reserve_exact(words - self.marks.len());
                #[cfg(feature = "gc-stress")]
                self.quarantine.reserve_exact(words - self.quarantine.len());
            }
            if self.rc_active && cap_slots > self.rc.capacity() {
                self.rc.reserve_exact(cap_slots - self.rc.len());
            }
            if self.inflated_count > 0 && words > self.inflated.capacity() {
                self.inflated.reserve_exact(words - self.inflated.len());
            }
            room.take(self.bytes().saturating_sub(before));
        }
        self.slot_count += 1;
        self.data.resize(self.slot_count * self.stride, 0);
        if self.rc_active {
            self.rc.push(initial_rc);
        }
        let (word, mask) = bit(slot);
        if word == self.live.len() {
            self.live.push(0);
            self.marks.push(0);
            if !self.inflated.is_empty() {
                self.inflated.push(0);
            }
            #[cfg(feature = "gc-stress")]
            self.quarantine.push(0);
        }
        self.live[word] |= mask;
        slot
    }

    #[cold]
    #[inline(never)]
    fn activate_rc(&mut self) {
        self.rc_active = true;
        let cap = (self.data.capacity() / self.stride).max(self.slot_count);
        self.rc.reserve_exact(cap);
        self.rc.resize(self.slot_count, 0);
        for (word_idx, &bits) in self.live.iter().enumerate() {
            let mut m = bits;
            while m != 0 {
                let low = m.trailing_zeros();
                m &= m - 1;
                let idx = word_idx * 64 + low as usize;
                if idx < self.slot_count {
                    self.rc[idx] = RC_SATURATED;
                }
            }
        }
    }

    #[inline(always)]
    pub(crate) fn encoded_ic_field(&self, field: usize) -> u32 {
        (u32::from(self.field_offsets[field]) << 2) | (self.types[field] as u32)
    }

    #[inline(always)]
    pub(crate) fn get_encoded(&self, slot: u32, encoded: u32) -> Value {
        self.check(slot);
        let base = (slot as usize) * self.stride + (encoded >> 2) as usize;
        if (encoded & 3) == PackedFieldType::Bool as u32 {
            Value::bool(self.data[base] != 0)
        } else {
            let bytes: [u8; 8] = self.data[base..base + 8].try_into().unwrap();
            Value::from_raw(u64::from_le_bytes(bytes))
        }
    }

    #[inline(always)]
    pub(crate) fn try_get_encoded_or_empty(&self, slot: u32, encoded: u32) -> Value {
        self.check(slot);
        let base = (slot as usize) * self.stride + (encoded >> 2) as usize;
        if (encoded & 3) == PackedFieldType::Bool as u32 {
            self.read_raw_bool_or_empty(base)
        } else {
            self.read_raw_u64_or_empty(base)
        }
    }

    #[inline(always)]
    pub(crate) fn set_encoded(&mut self, slot: u32, encoded: u32, value: Value) -> bool {
        self.check(slot);
        if self.is_inflated(slot)
            || (self.rc_active && has_unique_children_rc(self.rc[slot as usize]))
        {
            return false;
        }
        let base = (slot as usize) * self.stride + (encoded >> 2) as usize;
        match encoded & 3 {
            0 => {
                if !value.is_number() {
                    return false;
                }
                self.data[base..base + 8].copy_from_slice(&value.bits().to_le_bytes());
                true
            }
            1 => {
                let Some(b) = value.as_bool() else {
                    return false;
                };
                self.data[base] = u8::from(b);
                true
            }
            _ => {
                if value.is_empty() {
                    return false;
                }
                self.data[base..base + 8].copy_from_slice(&value.bits().to_le_bytes());
                true
            }
        }
    }

    #[inline(always)]
    pub fn get_field(&self, slot: u32, field: usize) -> Value {
        self.check(slot);
        let meta = self.fields[field];
        self.get_field_meta(slot, meta)
    }

    #[inline(always)]
    pub(crate) fn get_field_meta(&self, slot: u32, meta: PackedFieldMeta) -> Value {
        self.check(slot);
        let base = (slot as usize) * self.stride + meta.offset as usize;
        match meta.ty {
            PackedFieldType::Number | PackedFieldType::Any => {
                let bytes: [u8; 8] = self.data[base..base + 8].try_into().unwrap();
                Value::from_raw(u64::from_le_bytes(bytes))
            }
            PackedFieldType::Bool => {
                if self.data[base] != 0 {
                    Value::TRUE
                } else {
                    Value::FALSE
                }
            }
        }
    }

    /// Panic-free 8-byte slot read returning [`Value::EMPTY`] on bounds miss.
    #[inline(always)]
    fn read_raw_u64_or_empty(&self, base: usize) -> Value {
        let Some(s) = self.data.get(base..base + 8) else {
            return Value::EMPTY;
        };
        Value::from_raw(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    #[inline(always)]
    fn read_raw_bool_or_empty(&self, base: usize) -> Value {
        let Some(&b) = self.data.get(base) else {
            return Value::EMPTY;
        };
        if b != 0 { Value::TRUE } else { Value::FALSE }
    }

    #[inline(always)]
    pub fn set_field(&mut self, slot: u32, field: usize, value: Value) {
        self.check(slot);
        let meta = self.fields[field];
        self.set_field_meta(slot, meta, value);
    }

    #[inline(always)]
    pub(crate) fn set_field_meta(&mut self, slot: u32, meta: PackedFieldMeta, value: Value) {
        self.check(slot);
        let base = (slot as usize) * self.stride + meta.offset as usize;
        match meta.ty {
            PackedFieldType::Number | PackedFieldType::Any => {
                self.data[base..base + 8].copy_from_slice(&value.bits().to_le_bytes());
            }
            PackedFieldType::Bool => {
                self.data[base] = u8::from(value.bits() == Value::TRUE.bits());
            }
        }
    }

    /// Overwrites all fields of `slot` on a pure-primitive (`!has_heap_fields()`)
    /// slab when every value in `values` matches the schema's field types.
    #[inline]
    pub(crate) fn try_overwrite_primitive_slot(&mut self, slot: u32, values: &[Value]) -> bool {
        debug_assert!(!self.has_heap_fields());
        if values.len() != self.fields.len() {
            return false;
        }
        self.check(slot);
        if self.all_number {
            for &v in values {
                if !v.is_number() {
                    return false;
                }
            }
            let base = (slot as usize) * self.stride;
            let byte_len = values.len() * 8;
            let Some(dst) = self.data.get_mut(base..base + byte_len) else {
                return false;
            };
            for (chunk, &v) in dst.as_chunks_mut::<8>().0.iter_mut().zip(values) {
                *chunk = v.bits().to_le_bytes();
            }
            true
        } else {
            for (meta, &v) in self.fields.iter().zip(values) {
                if !meta.ty.matches(v) {
                    return false;
                }
            }
            for (i, &v) in values.iter().enumerate() {
                let meta = self.fields[i];
                self.set_field_meta(slot, meta, v);
            }
            true
        }
    }

    /// Copies all packed field bytes from `src_slot` to `dst_slot` in one `memcpy`.
    #[inline]
    pub fn clone_slot_bytes(&mut self, dst_slot: u32, src_slot: u32) {
        self.check(src_slot);
        self.check(dst_slot);
        let src = (src_slot as usize) * self.stride;
        let dst = (dst_slot as usize) * self.stride;
        self.data.copy_within(src..src + self.stride, dst);
    }

    /// Clears all `Any` slots of `slot` to `Value::EMPTY` (used after inflation).
    pub fn clear_any_fields(&mut self, slot: u32) {
        let inst_base = (slot as usize) * self.stride;
        let empty = Value::EMPTY.bits().to_le_bytes();
        for &off in &self.any_offsets {
            let base = inst_base + off as usize;
            self.data[base..base + 8].copy_from_slice(&empty);
        }
    }

    /// Reads all `Any` slot values of `slot` that are heap values into `out`.
    #[inline]
    pub fn push_heap_fields(&self, slot: u32, out: &mut Vec<Value>) {
        if self.any_offsets.is_empty() {
            return;
        }
        let inst_base = (slot as usize) * self.stride;
        for &off in &self.any_offsets {
            let base = inst_base + off as usize;
            let bytes: [u8; 8] = self.data[base..base + 8].try_into().unwrap();
            let v = Value::from_raw(u64::from_le_bytes(bytes));
            if v.is_heap() {
                out.push(v);
            }
        }
    }

    #[inline(always)]
    pub fn rc(&self, slot: u32) -> u8 {
        self.check(slot);
        if !self.rc_active {
            RC_SATURATED
        } else {
            self.rc[slot as usize]
        }
    }

    #[inline]
    pub fn set_unique_rc(&mut self, slot: u32) -> i32 {
        self.check(slot);
        if !self.rc_active {
            self.activate_rc();
        }
        let c = &mut self.rc[slot as usize];
        let delta = if *c == 0 || *c == RC_SATURATED {
            self.unique_count += 1;
            1
        } else {
            0
        };
        *c = RC_UNIQUE_LEAF;
        delta
    }

    #[inline]
    pub fn mark_unique_parent(&mut self, slot: u32) {
        self.check(slot);
        if self.rc_active && self.rc[slot as usize] == RC_UNIQUE_LEAF {
            self.rc[slot as usize] = RC_UNIQUE_PARENT;
        }
    }

    /// Returns `true` if the slot transitioned from unique (`< 255`) to `RC_SATURATED`.
    #[inline]
    pub fn saturate_rc(&mut self, slot: u32) -> bool {
        if self.unique_count != 0 && self.is_live(slot) {
            let c = &mut self.rc[slot as usize];
            if *c > 0 && *c < RC_SATURATED {
                self.unique_count -= 1;
                *c = RC_SATURATED;
                return true;
            }
        }
        false
    }

    /// Marks `slot` as inflated. Returns `true` if its RC transitioned from unique to saturated.
    pub fn mark_inflated(&mut self, slot: u32) -> bool {
        let was_unique = self.saturate_rc(slot);
        if self.inflated.len() < self.live.len() {
            self.inflated.resize(self.live.len(), 0);
        }
        let (word, mask) = bit(slot);
        if self.inflated[word] & mask == 0 {
            self.inflated[word] |= mask;
            self.inflated_count += 1;
        }
        was_unique
    }

    /// Frees `slot` eagerly (Perceus `DropReg`). Returns `true` if `unique_count` decreased.
    #[inline]
    pub fn free_slot(&mut self, slot: u32) -> bool {
        self.check(slot);
        let (word, mask) = bit(slot);
        self.live[word] &= !mask;
        let dec_unique = if self.rc_active {
            let prev = self.rc[slot as usize];
            self.rc[slot as usize] = 0;
            if prev > 0 && prev < RC_SATURATED {
                self.unique_count -= 1;
                true
            } else {
                false
            }
        } else {
            false
        };
        #[cfg(feature = "gc-stress")]
        {
            self.quarantine[word] |= mask;
        }
        #[cfg(not(feature = "gc-stress"))]
        {
            self.free_count += 1;
            self.cursor = self.cursor.min(word);
        }
        self.live_count -= 1;
        dec_unique
    }

    #[inline(always)]
    pub fn mark(&mut self, slot: u32) -> bool {
        self.check(slot);
        let (word, mask) = bit(slot);
        let fresh = self.marks[word] & mask == 0;
        self.marks[word] |= mask;
        fresh
    }

    #[inline(always)]
    pub fn is_marked(&self, slot: u32) -> bool {
        let (word, mask) = bit(slot);
        self.marks.get(word).is_some_and(|w| w & mask != 0)
    }

    pub fn clear_marks(&mut self) {
        self.marks.fill(0);
    }

    /// Sweeps unmarked slots, invoking `on_free(slot)` for each dead slot that
    /// was inflated (so `PackedStore` can prune its cold maps). Returns
    /// `(freed_count, unique_freed)`.
    pub fn sweep(&mut self, mut on_inflated_dead: impl FnMut(u32)) -> (usize, u32) {
        let mut freed = 0usize;
        let mut unique_freed = 0u32;
        #[cfg(feature = "gc-stress")]
        let mut released_quarantine = 0usize;
        for word in 0..self.live.len() {
            #[cfg(feature = "gc-stress")]
            {
                let q = self.quarantine[word];
                if q != 0 {
                    released_quarantine += q.count_ones() as usize;
                    self.quarantine[word] = 0;
                }
            }
            let dead = self.live[word] & !self.marks[word];
            if dead != 0 {
                self.live[word] &= self.marks[word];
                let mut bits = dead;
                while bits != 0 {
                    let low = bits.trailing_zeros();
                    bits &= bits - 1;
                    let slot = word as u32 * 64 + low;
                    if self.rc_active {
                        let prev = self.rc[slot as usize];
                        self.rc[slot as usize] = 0;
                        if prev > 0 && prev < RC_SATURATED {
                            self.unique_count -= 1;
                            unique_freed += 1;
                        }
                    }
                    if self.inflated_count > 0 && word < self.inflated.len() {
                        let mask = 1u64 << low;
                        if self.inflated[word] & mask != 0 {
                            self.inflated[word] &= !mask;
                            self.inflated_count -= 1;
                            on_inflated_dead(slot);
                        }
                    }
                    freed += 1;
                }
            }
            self.marks[word] = 0;
        }
        self.live_count -= freed;
        #[cfg(feature = "gc-stress")]
        {
            self.free_count += released_quarantine;
            // Dead slots swept now enter quarantine until next sweep.
            let _ = freed;
        }
        #[cfg(not(feature = "gc-stress"))]
        {
            self.free_count += freed;
        }
        // Rewind cursor & trim dead tail when > 25% of capacity is trailing free.
        let last_live_word = self.live.iter().rposition(|&w| w != 0);
        let new_slots = match last_live_word {
            Some(w) => (w * 64 + (64 - self.live[w].leading_zeros() as usize)).min(self.slot_count),
            None => 0,
        };
        #[cfg(not(feature = "gc-stress"))]
        {
            let tail = self.slot_count - new_slots;
            if tail > 0 {
                self.slot_count = new_slots;
                self.free_count -= tail;
                let words = new_slots.div_ceil(64);
                self.live.truncate(words);
                self.marks.truncate(words);
                if !self.inflated.is_empty() {
                    self.inflated.truncate(words);
                }
                self.data.truncate(new_slots * self.stride);
                if self.rc_active {
                    self.rc.truncate(new_slots);
                }
                let cap_slots = self.data.capacity() / self.stride;
                if cap_slots > 64 && cap_slots - new_slots > cap_slots / 4 {
                    self.data.shrink_to(new_slots * self.stride);
                    self.live.shrink_to(words);
                    self.marks.shrink_to(words);
                    if !self.inflated.is_empty() {
                        self.inflated.shrink_to(words);
                    }
                    if self.rc_active {
                        self.rc.shrink_to(new_slots);
                    }
                }
            }
            self.cursor = 0;
        }
        #[cfg(feature = "gc-stress")]
        {
            let _ = new_slots;
            self.cursor = 0;
        }
        (freed, unique_freed)
    }

    pub fn live_indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.live.iter().enumerate().flat_map(|(w, &bits)| {
            struct Bits {
                base: u32,
                bits: u64,
            }
            impl Iterator for Bits {
                type Item = u32;
                fn next(&mut self) -> Option<u32> {
                    if self.bits == 0 {
                        return None;
                    }
                    let low = self.bits.trailing_zeros();
                    self.bits &= self.bits - 1;
                    Some(self.base + low)
                }
            }
            Bits {
                base: w as u32 * 64,
                bits,
            }
        })
    }

    pub fn live_count(&self) -> usize {
        self.live_count
    }

    pub fn slot_count(&self) -> usize {
        self.slot_count
    }

    pub fn used_bytes(&self) -> usize {
        self.live_count * self.stride
    }

    pub fn bytes(&self) -> usize {
        self.data.capacity()
            + self.live.capacity() * 8
            + self.marks.capacity() * 8
            + self.rc.capacity()
            + self.inflated.capacity() * 8
    }

    pub fn growth_bytes(&self) -> usize {
        if self.free_count != 0 {
            return 0;
        }
        let old = self.data.capacity() / self.stride;
        if self.slot_count < old {
            return 0;
        }
        let new = grown_capacity(old, self.slot_count + 1, self.stride);
        (new - old) * self.stride
    }

    pub fn verify_marks_equal_live(&self) {
        for (w, (&l, &m)) in self.live.iter().zip(self.marks.iter()).enumerate() {
            if l != m {
                let diff = l ^ m;
                let low = diff.trailing_zeros();
                let idx = w as u32 * 64 + low;
                panic!(
                    "gc verify: packed struct slot {idx} is {}",
                    if l & (1 << low) != 0 {
                        "live but unreachable"
                    } else {
                        "reachable but freed"
                    }
                );
            }
        }
        if self.rc_active {
            let mut counted_unique = 0u32;
            for i in 0..self.slot_count {
                let live = self.is_live(i as u32);
                let c = self.rc[i];
                if live {
                    assert!(c != 0, "gc verify: live packed slot {i} has rc 0");
                    if c < RC_SATURATED {
                        counted_unique += 1;
                    }
                } else {
                    assert!(
                        c == 0,
                        "gc verify: free packed slot {i} has non-zero rc {c}"
                    );
                }
            }
            assert_eq!(
                counted_unique, self.unique_count,
                "gc verify: packed slab unique_count mismatch"
            );
        }
    }
}

type SchemaKey = (ObjectId, Box<[StringId]>, Box<[PackedFieldType]>);

const UNIT_MRU_LEN: usize = 16;

/// Heap-owned collection of all [`PackedSlab`]s plus the cold inflation table.
pub struct PackedStore {
    slabs: Vec<PackedSlab>,
    by_key: FxHashMap<SchemaKey, u16>,
    unit_mru: [(u64, u16); UNIT_MRU_LEN],
    unit_cache: FxHashMap<(u32, u16), u16>,
    /// Cold inflation table: `StructId -> backing ObjectId`.
    pub(crate) inflated: FxHashMap<StructId, ObjectId>,
    /// Reverse cold inflation table: `backing ObjectId -> StructId`, preserving
    /// `Object.getPrototypeOf(x) === v` identity if an inflated struct is used as a prototype.
    pub(crate) inflated_reverse: FxHashMap<ObjectId, StructId>,
    /// Total live unique (`rc < 255`) instances across all slabs.
    unique_count: u32,
    /// Cumulative `PackedStruct` instances allocated as or transitioned into `RC_SATURATED` (`E7`).
    saturated_count: u64,
    /// Cumulative unique `PackedStruct` instances transitioned into `RC_SATURATED` (`E7`).
    perceus_saturations: u64,
}

impl Default for PackedStore {
    fn default() -> Self {
        PackedStore {
            slabs: Vec::new(),
            by_key: FxHashMap::default(),
            unit_mru: [(u64::MAX, 0); UNIT_MRU_LEN],
            unit_cache: FxHashMap::default(),
            inflated: FxHashMap::default(),
            inflated_reverse: FxHashMap::default(),
            unique_count: 0,
            saturated_count: 0,
            perceus_saturations: 0,
        }
    }
}

impl PackedStore {
    #[inline(always)]
    pub fn has_unique(&self) -> bool {
        self.unique_count != 0
    }

    #[inline(always)]
    pub fn unique_count(&self) -> u32 {
        self.unique_count
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.slabs.is_empty()
    }

    #[inline(always)]
    pub fn slabs(&self) -> &[PackedSlab] {
        &self.slabs
    }

    #[inline(always)]
    pub fn slab(&self, schema: u16) -> &PackedSlab {
        &self.slabs[schema as usize]
    }

    #[inline(always)]
    pub fn slab_mut(&mut self, schema: u16) -> &mut PackedSlab {
        &mut self.slabs[schema as usize]
    }

    /// Non-allocating fast path for `GetPackedSlot` returning [`Value::EMPTY`]
    /// on miss (single-register return ABI without 16-byte `Option<Value>`).
    #[inline(always)]
    pub(crate) fn fast_get_slot_or_empty(
        &self,
        object: Value,
        c: u8,
        key: crate::PropertyKey,
    ) -> Value {
        let Some(sid) = object.as_struct() else {
            return Value::EMPTY;
        };
        let Some(slab) = self.slabs.get(sid.schema() as usize) else {
            return Value::EMPTY;
        };
        if !slab.is_clean() {
            return Value::EMPTY;
        }
        let Some(&meta) = slab.fields.get((c & 0x7f) as usize) else {
            return Value::EMPTY;
        };
        if meta.key.0 != key.raw() {
            return Value::EMPTY;
        }
        slab.check(sid.slot());
        let base = (sid.slot() as usize) * slab.stride + meta.offset as usize;
        match meta.ty {
            PackedFieldType::Number => slab.read_raw_u64_or_empty(base),
            PackedFieldType::Any if (c & 0x80) == 0 => slab.read_raw_u64_or_empty(base),
            PackedFieldType::Bool => slab.read_raw_bool_or_empty(base),
            PackedFieldType::Any => Value::EMPTY,
        }
    }

    #[inline]
    pub(crate) fn fast_get_slot(
        &self,
        object: Value,
        c: u8,
        key: crate::PropertyKey,
    ) -> Option<Value> {
        let v = self.fast_get_slot_or_empty(object, c, key);
        (!v.is_empty()).then_some(v)
    }

    /// Non-allocating fast path for `SetPackedSlot` when `object` is an
    /// uninflated `PackedStruct` matching `slot = c & 0x7f`, `key`, and `value`
    /// (with `value` statically `<= STATE_SAFE` per `validate.rs`).
    #[inline(always)]
    pub(crate) fn fast_set_slot(
        &mut self,
        object: Value,
        value: Value,
        c: u8,
        key: crate::PropertyKey,
    ) -> bool {
        let Some(sid) = object.as_struct() else {
            return false;
        };
        let Some(slab) = self.slabs.get_mut(sid.schema() as usize) else {
            return false;
        };
        if !slab.is_clean() {
            return false;
        }
        let Some(&meta) = slab.fields.get((c & 0x7f) as usize) else {
            return false;
        };
        if meta.key.0 != key.raw() {
            return false;
        }
        slab.check(sid.slot());
        let base = (sid.slot() as usize) * slab.stride + meta.offset as usize;
        match meta.ty {
            PackedFieldType::Number => {
                if !value.is_number() {
                    return false;
                }
                let Some(dst) = slab.data.get_mut(base..base + 8) else {
                    return false;
                };
                dst.copy_from_slice(&value.bits().to_le_bytes());
                true
            }
            PackedFieldType::Bool => {
                let bits = value.bits();
                if bits != Value::FALSE.bits() && bits != Value::TRUE.bits() {
                    return false;
                }
                let Some(dst) = slab.data.get_mut(base) else {
                    return false;
                };
                *dst = u8::from(bits == Value::TRUE.bits());
                true
            }
            PackedFieldType::Any => {
                if value.is_empty()
                    || (slab.rc_active
                        && slab
                            .rc
                            .get(sid.slot() as usize)
                            .is_some_and(|&rc| has_unique_children_rc(rc)))
                {
                    return false;
                }
                let Some(dst) = slab.data.get_mut(base..base + 8) else {
                    return false;
                };
                dst.copy_from_slice(&value.bits().to_le_bytes());
                true
            }
        }
    }

    /// Panic-free saturation for a verified `RC_UNIQUE_LEAF` slot in `fast_packed_write`.
    #[inline(always)]
    pub(crate) fn saturate_known_leaf_rc(&mut self, id: StructId) {
        if let Some(slab) = self.slabs.get_mut(id.schema() as usize)
            && let Some(rc) = slab.rc.get_mut(id.slot() as usize)
            && *rc < RC_SATURATED
        {
            *rc = RC_SATURATED;
            slab.unique_count -= 1;
            self.unique_count -= 1;
            self.saturated_count += 1;
            self.perceus_saturations += 1;
        }
    }

    /// O(1) MRU check that `(unit_id, desc_idx)` is already mapped to `schema_id`
    /// and returns a mutable reference to its [`PackedSlab`].
    #[inline(always)]
    pub(crate) fn slab_mut_if_unit_mru(
        &mut self,
        unit_id: u32,
        desc_idx: u16,
        schema_id: u16,
    ) -> Option<&mut PackedSlab> {
        let tag = ((unit_id as u64) << 16) | (desc_idx as u64);
        let mru_idx =
            ((unit_id as usize).wrapping_mul(31) ^ (desc_idx as usize)) & (UNIT_MRU_LEN - 1);
        if self.unit_mru[mru_idx] != (tag, schema_id) {
            return None;
        }
        self.slabs.get_mut(schema_id as usize)
    }

    #[inline(always)]
    pub(crate) fn rc_at(&self, id: StructId) -> Option<u8> {
        self.slabs
            .get(id.schema() as usize)?
            .rc
            .get(id.slot() as usize)
            .copied()
    }

    /// Registers or finds a schema for `(prototype, keys, types)`.
    /// Returns `None` if the 1024-schema limit is reached.
    pub fn intern_schema(
        &mut self,
        prototype: ObjectId,
        keys: &[StringId],
        types: &[PackedFieldType],
    ) -> Option<u16> {
        let key: SchemaKey = (prototype, keys.into(), types.into());
        if let Some(&id) = self.by_key.get(&key) {
            return Some(id);
        }
        if self.slabs.len() >= StructId::MAX_SCHEMAS {
            return None;
        }
        let id = self.slabs.len() as u16;
        self.slabs
            .push(PackedSlab::new(prototype, key.1.clone(), key.2.clone()));
        self.by_key.insert(key, id);
        Some(id)
    }

    /// Resolves `(unit_id, desc_idx)` to its `schema_id` (`u16`), caching it.
    #[inline]
    pub fn resolve_unit_schema(
        &mut self,
        unit_id: u32,
        desc_idx: u16,
        prototype: ObjectId,
        desc: &PackedSchemaDesc,
    ) -> Option<u16> {
        let tag = ((unit_id as u64) << 16) | (desc_idx as u64);
        let mru_idx =
            ((unit_id as usize).wrapping_mul(31) ^ (desc_idx as usize)) & (UNIT_MRU_LEN - 1);
        let cached = self.unit_mru[mru_idx];
        if cached.0 == tag {
            return Some(cached.1);
        }
        if let Some(&id) = self.unit_cache.get(&(unit_id, desc_idx)) {
            self.unit_mru[mru_idx] = (tag, id);
            return Some(id);
        }
        let id = self.intern_schema(prototype, &desc.keys, &desc.types)?;
        self.unit_cache.insert((unit_id, desc_idx), id);
        self.unit_mru[mru_idx] = (tag, id);
        Some(id)
    }

    pub fn release_unit(&mut self, unit_id: u32) {
        if !self.unit_cache.is_empty() {
            self.unit_cache.retain(|&(u, _), _| u != unit_id);
            for slot in &mut self.unit_mru {
                if slot.0 != u64::MAX && (slot.0 >> 16) as u32 == unit_id {
                    *slot = (u64::MAX, 0);
                }
            }
        }
    }

    #[inline(always)]
    pub fn is_live(&self, id: StructId) -> bool {
        let schema = id.schema() as usize;
        schema < self.slabs.len() && self.slabs[schema].is_live(id.slot())
    }

    #[inline(always)]
    pub fn is_marked(&self, id: StructId) -> bool {
        let schema = id.schema() as usize;
        schema < self.slabs.len() && self.slabs[schema].is_marked(id.slot())
    }

    #[inline(always)]
    pub fn is_unique(&self, id: StructId) -> bool {
        self.is_live(id) && self.slabs[id.schema() as usize].rc(id.slot()) < RC_SATURATED
    }

    #[inline(always)]
    pub fn rc(&self, id: StructId) -> u8 {
        self.slabs[id.schema() as usize].rc(id.slot())
    }

    #[inline]
    pub fn alloc_in(&mut self, schema: u16, initial_rc: u8, room: &mut Room) -> Option<StructId> {
        let slot = self.slabs[schema as usize].alloc(initial_rc, room)?;
        if initial_rc < RC_SATURATED {
            self.unique_count += 1;
        } else {
            self.saturated_count += 1;
        }
        Some(StructId::new(schema, slot))
    }

    #[inline]
    pub fn set_unique_rc(&mut self, id: StructId) {
        let delta = self.slabs[id.schema() as usize].set_unique_rc(id.slot());
        if delta > 0 {
            self.unique_count += 1;
            self.saturated_count = self.saturated_count.saturating_sub(1);
        }
    }

    #[inline]
    pub fn mark_unique_parent(&mut self, id: StructId) {
        self.slabs[id.schema() as usize].mark_unique_parent(id.slot());
    }

    #[inline]
    pub fn saturate_rc(&mut self, id: StructId) -> u8 {
        let slab = &mut self.slabs[id.schema() as usize];
        if !slab.is_live(id.slot()) {
            return RC_SATURATED;
        }
        let prev = slab.rc(id.slot());
        if slab.saturate_rc(id.slot()) {
            self.unique_count -= 1;
            self.saturated_count += 1;
            self.perceus_saturations += 1;
        }
        prev
    }

    /// Eagerly frees a unique `StructId` (`rc == 1` or `0x81`). If the slot
    /// had unique children (`RC_UNIQUE_PARENT`), pushes its `Any` heap fields
    /// into `cascade_out` before returning.
    #[inline]
    pub fn drop_unique(&mut self, id: StructId, cascade_out: &mut Vec<Value>) -> bool {
        let schema = id.schema() as usize;
        if schema >= self.slabs.len() || !self.slabs[schema].is_live(id.slot()) {
            return false;
        }
        let slab = &mut self.slabs[schema];
        let rc = slab.rc(id.slot());
        if !is_unique_rc(rc) {
            return false;
        }
        if slab.is_inflated(id.slot()) {
            if slab.saturate_rc(id.slot()) {
                self.unique_count -= 1;
                self.saturated_count += 1;
                self.perceus_saturations += 1;
            }
            return false;
        }
        if has_unique_children_rc(rc) && slab.has_heap_fields() {
            slab.push_heap_fields(id.slot(), cascade_out);
        }
        if slab.free_slot(id.slot()) {
            self.unique_count -= 1;
        }
        true
    }

    /// Records `id -> obj_id` in the cold inflation tables and marks the slab slot inflated.
    pub fn record_inflated(&mut self, id: StructId, obj_id: ObjectId) {
        let slab = &mut self.slabs[id.schema() as usize];
        if slab.mark_inflated(id.slot()) {
            self.unique_count -= 1;
            self.saturated_count += 1;
            self.perceus_saturations += 1;
        }
        slab.clear_any_fields(id.slot());
        self.inflated.insert(id, obj_id);
        self.inflated_reverse.insert(obj_id, id);
    }

    #[inline]
    pub fn saturated_count(&self) -> u64 {
        self.saturated_count
    }

    #[inline]
    pub fn perceus_saturations(&self) -> u64 {
        self.perceus_saturations
    }

    #[inline]
    pub fn reset_telemetry(&mut self) {
        self.saturated_count = 0;
        self.perceus_saturations = 0;
    }

    #[inline(always)]
    pub fn inflated_object(&self, id: StructId) -> Option<ObjectId> {
        if self.inflated.is_empty() {
            None
        } else {
            self.inflated.get(&id).copied()
        }
    }

    #[inline(always)]
    pub fn reverse_struct(&self, obj: ObjectId) -> Option<StructId> {
        if self.inflated_reverse.is_empty() {
            None
        } else {
            self.inflated_reverse.get(&obj).copied()
        }
    }

    pub fn sweep(&mut self) -> usize {
        let mut total_freed = 0usize;
        let inflated = &mut self.inflated;
        let inflated_reverse = &mut self.inflated_reverse;
        for (schema_idx, slab) in self.slabs.iter_mut().enumerate() {
            let schema = schema_idx as u16;
            let (freed, unique_freed) = slab.sweep(|slot| {
                let sid = StructId::new(schema, slot);
                if let Some(obj_id) = inflated.remove(&sid) {
                    inflated_reverse.remove(&obj_id);
                }
            });
            total_freed += freed;
            self.unique_count -= unique_freed;
        }
        total_freed
    }

    pub fn clear_marks(&mut self) {
        for slab in &mut self.slabs {
            slab.clear_marks();
        }
    }

    pub fn live_count(&self) -> usize {
        self.slabs.iter().map(|s| s.live_count()).sum()
    }

    pub fn slot_count(&self) -> usize {
        self.slabs.iter().map(|s| s.slot_count()).sum()
    }

    pub fn used_bytes(&self) -> usize {
        self.slabs.iter().map(|s| s.used_bytes()).sum()
    }

    pub fn bytes(&self) -> usize {
        self.slabs.iter().map(|s| s.bytes()).sum::<usize>()
            + self.inflated.capacity() * (size_of::<StructId>() + size_of::<ObjectId>())
            + self.inflated_reverse.capacity() * (size_of::<ObjectId>() + size_of::<StructId>())
    }

    pub fn verify(&self) {
        let mut total_unique = 0u32;
        for slab in &self.slabs {
            slab.verify_marks_equal_live();
            total_unique += slab.unique_count;
        }
        assert_eq!(
            total_unique, self.unique_count,
            "gc verify: packed store unique_count mismatch"
        );
    }
}
