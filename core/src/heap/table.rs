//! The ordered hash table of `Map`, `Set`, `WeakMap` and `WeakSet`.
//!
//! The entries live in the record's internal slots, one or two values each
//! (`width`), in insertion order; a deleted entry's key is `Value::EMPTY`.
//! [`Table`] holds the open-addressing index over them and each entry's
//! hash. When tombstones outnumber the live entries the slots compact, and
//! every live iterator's cursor (registered as a weak reference, so an
//! abandoned iterator costs nothing once collected) is moved to the same
//! entry's new position.

use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::Cell;

use super::growth::Growth;
use super::object::InternalData;
use super::{Heap, HeapError};
use crate::value::{Kind, ObjectId, Value};

/// An empty index bucket.
const VACANT: u32 = 0;
/// A bucket whose entry was deleted.
const DELETED: u32 = u32::MAX;

/// A weak cursor keeps this allocation alive through compaction.
const CURSOR_BYTES: usize = super::growth::shared_storage::<Cell<u32>>();

/// The index and bookkeeping of one collection.
#[derive(Debug)]
pub struct Table {
    width: usize,
    /// Buckets: [`VACANT`], [`DELETED`], or an entry number plus one.
    index: Vec<u32>,
    /// Each entry's hash, live or deleted.
    hashes: Vec<u32>,
    live: usize,
    cursors: Vec<Weak<Cell<u32>>>,
}

impl Table {
    pub fn new(width: usize) -> Self {
        Table {
            width,
            index: Vec::new(),
            hashes: Vec::new(),
            live: 0,
            cursors: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// Whether deleted entry `entry` is a QuickJS zombie: the record a live
    /// iterator last returned, which QuickJS keeps linked (and its printer
    /// shows as an empty item) until the iterator moves on.
    pub fn is_zombie(&self, entry: usize) -> bool {
        self.cursors.iter().any(|cursor| {
            cursor
                .upgrade()
                .is_some_and(|cursor| cursor.get() as usize == entry + 1)
        })
    }

    /// Entries, live or deleted: the bound of an iteration cursor.
    pub fn entries(&self) -> usize {
        self.hashes.len()
    }

    pub fn owned_bytes(&self) -> usize {
        (self.index.capacity() + self.hashes.capacity()) * size_of::<u32>()
            + self.cursors.capacity() * size_of::<Weak<Cell<u32>>>()
            + self.cursors.len() * CURSOR_BYTES
    }

    fn insert_index(&mut self, hash: u32, entry: usize) {
        let mask = self.index.len() - 1;
        let mut bucket = hash as usize & mask;
        while self.index[bucket] != VACANT && self.index[bucket] != DELETED {
            bucket = (bucket + 1) & mask;
        }
        self.index[bucket] = entry as u32 + 1;
    }

    /// Rebuilds the index with room for `entries` entries.
    fn rebuild(&mut self, entries: usize, slots: &[Value]) {
        if entries == 0 {
            self.index.clear();
            return;
        }
        let buckets = (entries * 2).next_power_of_two().max(8);
        debug_assert!(buckets <= self.index.capacity());
        self.index.clear();
        self.index.resize(buckets, VACANT);
        for entry in 0..self.hashes.len() {
            if !slots[entry * self.width].is_empty() {
                self.insert_index(self.hashes[entry], entry);
            }
        }
    }
}

/// Deletes entry `entry` of a collection record without compacting (the
/// collector's removal of a dead weak key).
pub(crate) fn tombstone(internal: &mut super::object::Internal, entry: usize) {
    let InternalData::Table(table) = &mut internal.data else {
        unreachable!("a collection");
    };
    let width = table.width;
    let hash = table.hashes[entry];
    let mask = table.index.len() - 1;
    let mut bucket = hash as usize & mask;
    while table.index[bucket] != entry as u32 + 1 {
        bucket = (bucket + 1) & mask;
    }
    table.index[bucket] = DELETED;
    table.live -= 1;
    for slot in &mut internal.slots[entry * width..entry * width + width] {
        *slot = Value::EMPTY;
    }
}

impl Heap {
    /// The hash of a key under `SameValueZero`: numbers by value (so `1` and
    /// `1.0` and `-0` and `+0` agree), strings and BigInts by content,
    /// everything else by identity.
    pub(crate) fn table_hash(&self, key: Value) -> u32 {
        let bits = match key.kind() {
            Kind::Int32 | Kind::Number => {
                let number = key.as_f64().unwrap();
                if number == 0.0 {
                    0
                } else if number.is_nan() {
                    0x7FF8_0000_0000_0000
                } else {
                    number.to_bits()
                }
            }
            Kind::String => return self.string(key.as_string().unwrap()).hash(),
            Kind::BigInt => {
                let record = self.bigint(key.as_bigint().unwrap());
                let mut hash = u64::from(record.negative);
                for &limb in record.limbs.iter() {
                    hash = hash.rotate_left(5) ^ limb;
                }
                hash
            }
            _ => key.bits(),
        };
        let mixed = bits.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (mixed >> 32) as u32 ^ mixed as u32
    }

    pub(crate) fn table(&self, object: ObjectId) -> &Table {
        match &self.internal(object).data {
            InternalData::Table(table) => table,
            _ => unreachable!("a collection"),
        }
    }

    fn table_mut(&mut self, object: ObjectId) -> &mut Table {
        match &mut self.internal_mut(object).data {
            InternalData::Table(table) => table,
            _ => unreachable!("a collection"),
        }
    }

    /// The entry number of `key`, if present.
    pub(crate) fn table_find(&self, object: ObjectId, key: Value) -> Option<usize> {
        let table = self.table(object);
        if table.live == 0 {
            return None;
        }
        let hash = self.table_hash(key);
        let slots = &self.internal(object).slots;
        let mask = table.index.len() - 1;
        let mut bucket = hash as usize & mask;
        loop {
            match table.index[bucket] {
                VACANT => return None,
                DELETED => {}
                entry => {
                    let entry = entry as usize - 1;
                    if table.hashes[entry] == hash
                        && crate::vm::ops::same_value_zero_heap(
                            self,
                            slots[entry * table.width],
                            key,
                        )
                    {
                        return Some(entry);
                    }
                }
            }
            bucket = (bucket + 1) & mask;
        }
    }

    /// The value of a map's `key`.
    pub(crate) fn table_get(&self, object: ObjectId, key: Value) -> Option<Value> {
        let entry = self.table_find(object, key)?;
        let width = self.table(object).width;
        Some(self.internal(object).slots[entry * width + width - 1])
    }

    /// Adds `key` (with `value` for a map) or replaces its value. `-0` is
    /// stored as `+0`.
    pub(crate) fn table_set(
        &mut self,
        object: ObjectId,
        key: Value,
        value: Value,
    ) -> Result<(), HeapError> {
        let key = if key.as_f64() == Some(0.0) {
            Value::int32(0)
        } else {
            key
        };
        let width = self.table(object).width;
        if let Some(entry) = self.table_find(object, key) {
            if width == 2 {
                self.internal_mut(object).slots[entry * 2 + 1] = value;
            }
            return Ok(());
        }
        let hash = self.table_hash(key);
        self.reserve_table_entry(object, key, value)?;
        let internal = self.internal_mut(object);
        internal.slots.push(key);
        if width == 2 {
            internal.slots.push(value);
        }
        let InternalData::Table(table) = &mut internal.data else {
            unreachable!("a collection");
        };
        let entry = table.hashes.len();
        table.hashes.push(hash);
        table.live += 1;
        // Keep the index at most half full, counting deleted buckets.
        if (entry + 1) * 2 > table.index.len() {
            let entries = table.live.max(entry + 1);
            table.rebuild(entries, &internal.slots);
        } else {
            table.insert_index(hash, entry);
        }
        Ok(())
    }

    /// Reserve all three arrays before publishing any part of an entry.
    /// Dead entries can be compacted, so a caller must look up an entry
    /// again after reserving.
    pub(crate) fn reserve_table_entry(
        &mut self,
        object: ObjectId,
        key: Value,
        value: Value,
    ) -> Result<(), HeapError> {
        let internal = self.internal(object);
        let InternalData::Table(table) = &internal.data else {
            unreachable!("a collection");
        };
        let entries = table.entries() + 1;
        if entries <= table.hashes.capacity()
            && entries * 2 <= table.index.capacity()
            && internal.slots.len() + table.width <= internal.slots.capacity()
        {
            return Ok(());
        }
        self.grow_table(object, key, value)
    }

    #[inline(never)]
    fn grow_table(&mut self, object: ObjectId, key: Value, value: Value) -> Result<(), HeapError> {
        let internal = self.internal(object);
        let table = self.table(object);
        if table.live * 2 < table.entries() {
            self.table_compact(object);
            return Ok(());
        }
        let entries = table.entries() + 1;
        let buckets = (entries * 2)
            .checked_next_power_of_two()
            .ok_or(HeapError::OutOfMemory)?
            .max(8);
        let slots = Growth::for_len(&internal.slots, internal.slots.len() + table.width);
        let hashes = Growth::for_len(&table.hashes, entries);
        let index = Growth::for_len(&table.index, buckets);
        let extra = slots
            .bytes
            .saturating_add(hashes.bytes)
            .saturating_add(index.bytes);
        if let Err(error) = self.charge(extra, &[Value::object(object), key, value]) {
            // The cap check itself may have collected a weak key. One
            // tombstone suffices to append without growing any array.
            let table = self.table(object);
            if table.live < table.entries() {
                self.table_compact(object);
                return Ok(());
            }
            return Err(error);
        }
        let internal = self.internal_mut(object);
        let before = internal.owned_bytes();
        let InternalData::Table(table) = &mut internal.data else {
            unreachable!("a collection");
        };
        // If the allocator rejects a later reserve, keep any spare capacity
        // already obtained charged. No lengths or live entries have changed.
        let result = slots
            .reserve(&mut internal.slots)
            .and_then(|()| hashes.reserve(&mut table.hashes))
            .and_then(|()| index.reserve(&mut table.index));
        let after = internal.owned_bytes();
        self.payloads.internals.adjust_extra(before, after);
        result
    }

    /// Deletes `key`; whether it was present.
    pub(crate) fn table_delete(&mut self, object: ObjectId, key: Value) -> bool {
        let Some(entry) = self.table_find(object, key) else {
            return false;
        };
        self.table_delete_entry(object, entry);
        true
    }

    /// Deletes entry `entry` (live), compacting when tombstones dominate.
    pub(crate) fn table_delete_entry(&mut self, object: ObjectId, entry: usize) {
        let internal = self.internal_mut(object);
        let InternalData::Table(table) = &mut internal.data else {
            unreachable!("a collection");
        };
        let width = table.width;
        let hash = table.hashes[entry];
        let mask = table.index.len() - 1;
        let mut bucket = hash as usize & mask;
        while table.index[bucket] != entry as u32 + 1 {
            bucket = (bucket + 1) & mask;
        }
        table.index[bucket] = DELETED;
        table.live -= 1;
        for slot in &mut internal.slots[entry * width..entry * width + width] {
            *slot = Value::EMPTY;
        }
        if table.hashes.len() >= 16 && table.live * 2 < table.hashes.len() {
            self.table_compact(object);
        }
    }

    /// Deletes every entry.
    pub(crate) fn table_clear(&mut self, object: ObjectId) {
        let internal = self.internal_mut(object);
        internal.slots.fill(Value::EMPTY);
        self.table_compact(object);
    }

    /// Drops the deleted entries and moves every live cursor to the new
    /// position of the entry it was at.
    fn table_compact(&mut self, object: ObjectId) {
        let internal = self.internal_mut(object);
        let InternalData::Table(table) = &mut internal.data else {
            unreachable!("a collection");
        };
        let width = table.width;
        let entries = table.hashes.len();
        if entries == 0 {
            return;
        }
        // The index holds at least twice as many buckets as entries. Reuse
        // it for the live prefix counts until the rebuild below.
        let before = &mut table.index;
        let mut kept = 0u32;
        let mut write = 0;
        for (entry, count) in before[..entries].iter_mut().enumerate() {
            *count = kept;
            if !internal.slots[entry * width].is_empty() {
                for offset in 0..width {
                    internal.slots[write * width + offset] = internal.slots[entry * width + offset];
                }
                table.hashes[write] = table.hashes[entry];
                write += 1;
                kept += 1;
            }
        }
        before[entries] = kept;
        internal.slots.truncate(write * width);
        table.hashes.truncate(write);
        let old = table.cursors.len();
        table.cursors.retain(|cursor| match cursor.upgrade() {
            Some(cursor) => {
                let at = (cursor.get() as usize).min(entries);
                cursor.set(before[at]);
                true
            }
            None => false,
        });
        table.live = write;
        table.rebuild(write, &internal.slots);
        let released = (old - table.cursors.len()) * CURSOR_BYTES;
        self.payloads.internals.adjust_extra(released, 0);
    }

    /// A cursor at the first entry, moved by compactions.
    pub(crate) fn table_cursor(&mut self, object: ObjectId) -> Result<Rc<Cell<u32>>, HeapError> {
        let cursors = &mut self.table_mut(object).cursors;
        let old = cursors.len();
        cursors.retain(|cursor| cursor.strong_count() > 0);
        let released = (old - cursors.len()) * CURSOR_BYTES;
        let growth = Growth::for_len(cursors, cursors.len() + 1);
        self.payloads.internals.adjust_extra(released, 0);
        let extra = growth.bytes + CURSOR_BYTES;
        self.charge(extra, &[Value::object(object)])?;
        let cursors = &mut self.table_mut(object).cursors;
        growth.reserve(cursors)?;
        let cursor = Rc::new(Cell::new(0));
        cursors.push(Rc::downgrade(&cursor));
        self.payloads.internals.adjust_extra(0, extra);
        Ok(cursor)
    }

    /// The live entry at or after `cursor` (its key and value, the value
    /// being the key for a set), advancing the cursor past it.
    pub(crate) fn table_next(
        &self,
        object: ObjectId,
        cursor: &Cell<u32>,
    ) -> Option<(Value, Value)> {
        let table = self.table(object);
        let slots = &self.internal(object).slots;
        let width = table.width;
        let mut entry = cursor.get() as usize;
        while entry < table.hashes.len() {
            let key = slots[entry * width];
            entry += 1;
            if !key.is_empty() {
                cursor.set(entry as u32);
                return Some((key, slots[entry * width - 1]));
            }
        }
        cursor.set(entry as u32);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::object::{InternalTag, ObjectKind};
    use alloc::boxed::Box;

    #[test]
    fn a_failed_request_leaves_no_partial_internal_slots() {
        let mut heap = Heap::default();
        let queue = heap
            .alloc_internal(
                ObjectKind::Builtin,
                InternalTag::NativeData,
                None,
                0,
                &[],
                InternalData::Bytes(Vec::with_capacity(37)),
                0,
            )
            .unwrap();
        let root = heap.handles().create(Value::object(queue));
        heap.collect();
        heap.collect();
        assert_eq!(heap.payloads.internals.extra_bytes(), 37);
        let request = [Value::TRUE; 5];
        let cap = heap.bytes() + 4 * size_of::<Value>();
        heap.gc_mut().limits.max_bytes = cap;
        assert_eq!(
            heap.extend_internal_slots(queue, &request),
            Err(HeapError::OutOfMemory)
        );
        assert!(heap.internal(queue).slots.is_empty());
        assert_eq!(heap.payloads.internals.extra_bytes(), 37);
        heap.gc_mut().limits.max_bytes = cap + size_of::<Value>();
        heap.extend_internal_slots(queue, &request).unwrap();
        assert_eq!(heap.internal(queue).slots, request);
        assert_eq!(heap.bytes(), cap + size_of::<Value>());
        heap.handles().release(root);
        heap.collect();
        assert_eq!(heap.payloads.internals.extra_bytes(), 0);
    }

    #[test]
    fn weak_collections_reuse_dead_entries_at_the_cap() {
        for (tag, width) in [(InternalTag::WeakMap, 2), (InternalTag::WeakSet, 1)] {
            let mut heap = Heap::default();
            let object = heap
                .alloc_internal(
                    ObjectKind::Builtin,
                    tag,
                    None,
                    0,
                    &[],
                    InternalData::Table(Box::new(Table::new(width))),
                    0,
                )
                .unwrap();
            let root = heap.handles().create(Value::object(object));
            let mut keys = Vec::new();
            for _ in 0..4 {
                let key = Value::object(heap.alloc_object(ObjectKind::Ordinary, None, 0).unwrap());
                keys.push(heap.handles().create(key));
                heap.table_set(object, key, Value::TRUE).unwrap();
            }
            let next = Value::object(heap.alloc_object(ObjectKind::Ordinary, None, 0).unwrap());
            let held = heap.handles().create(next);
            for key in keys {
                heap.handles().release(key);
            }
            heap.collect();
            heap.collect();
            assert!(heap.table(object).is_empty());
            let cap = heap.bytes();
            heap.gc_mut().limits.max_bytes = cap;
            heap.table_set(object, next, Value::TRUE).unwrap();
            assert!(heap.table_find(object, next).is_some());
            assert_eq!(heap.bytes(), cap);
            heap.handles().release(held);
            heap.handles().release(root);
            heap.collect();
            assert_eq!(heap.payloads.internals.extra_bytes(), 0);
        }
    }

    #[test]
    fn a_collection_reserves_its_slots_hashes_and_index_together() {
        for (tag, width) in [(InternalTag::Map, 2), (InternalTag::Set, 1)] {
            let mut heap = Heap::default();
            let object = heap
                .alloc_internal(
                    ObjectKind::Builtin,
                    tag,
                    None,
                    0,
                    &[],
                    InternalData::Table(Box::new(Table::new(width))),
                    0,
                )
                .unwrap();
            let root = heap.handles().create(Value::object(object));
            heap.collect();
            heap.collect();
            let empty = heap.bytes();
            heap.gc_mut().limits.max_bytes = empty + 4 * size_of::<Value>();
            let key = Value::int32(0);
            for _ in 0..100 {
                assert_eq!(
                    heap.table_set(object, key, Value::TRUE),
                    Err(HeapError::OutOfMemory)
                );
                assert!(heap.table(object).is_empty());
                assert_eq!(heap.table_get(object, key), None);
                assert_eq!(heap.bytes(), empty);
            }
            heap.gc_mut().limits.max_bytes = usize::MAX;
            for i in 0..64 {
                heap.table_set(object, Value::int32(i), Value::TRUE)
                    .unwrap();
            }
            heap.collect();
            let full = heap.bytes();
            assert_eq!(
                full,
                empty + 64 * (width * size_of::<Value>() + 3 * size_of::<u32>())
            );
            heap.gc_mut().limits.max_bytes = full;
            assert_eq!(heap.table_cursor(object), Err(HeapError::OutOfMemory));
            heap.table_set(object, key, Value::FALSE).unwrap();
            assert_eq!(
                heap.table_set(object, Value::int32(64), Value::TRUE),
                Err(HeapError::OutOfMemory)
            );
            assert_eq!(heap.table(object).len(), 64);
            assert_eq!(
                heap.table_get(object, key),
                Some(if width == 1 { key } else { Value::FALSE })
            );
            heap.table_clear(object);
            assert!(heap.table(object).is_empty());
            assert_eq!(heap.bytes(), full);
            heap.table_set(object, key, Value::TRUE).unwrap();
            heap.gc_mut().limits.max_bytes = usize::MAX;
            let cursor = heap.table_cursor(object).unwrap();
            let with_cursor = heap.bytes();
            drop(cursor);
            heap.table_clear(object);
            // The last weak handle releases both counts and the cursor,
            // including the alignment padding in their shared allocation.
            assert_eq!(
                heap.bytes(),
                with_cursor - size_of::<(usize, usize, Cell<u32>)>()
            );
            heap.handles().release(root);
            heap.collect();
            assert_eq!(heap.payloads.internals.extra_bytes(), 0);
        }
    }
}
