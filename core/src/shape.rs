//! Shapes: the transition tree, dictionary mode and prototype validity cells.
//!
//! A transition shape describes one property added on top of its parent; the
//! tree has one root per `(prototype, kind)`. Lookup walks `parent` for eight
//! properties or fewer and otherwise uses a table built on first lookup.
//! Transition shapes are immutable and shared; reconfiguring a property or
//! changing the prototype replays the object's keys from another root, so the
//! slots keep their positions.
//!
//! Dictionary mode gives an object an unshared shape with its own hash table
//! and insertion-ordered entry list. It is entered on deletion, past
//! [`DICTIONARY_THRESHOLD`] properties, and always for the global object.
//!
//! Only guarded prototype chains need `PrototypeInfo` records, with a
//! validity cell and the list of guarded objects that inherit from it. Any
//! change to a prototype object clears its cell and, through the dependents
//! lists, every cell downstream. A shape caches its prototype's cell; the
//! prototype IC records `(holder, slot, cell)` and tests one boolean.

use alloc::{boxed::Box, vec, vec::Vec};
use core::cell::OnceCell;
use core::fmt;
use core::mem::size_of_val;

use crate::builtins::Native;
use crate::heap::arena::Record;
use crate::heap::atom::{KeyKind, PropertyKey};
use crate::heap::growth::{Growth, MapGrowth};
use crate::heap::hash::FxHashMap;
use crate::heap::object::{NONE, ObjectKind, flags};
use crate::heap::values::{Range, ValueHeap};
use crate::heap::{Heap, HeapError, Need};
use crate::value::{ObjectId, ShapeId, ValidityCellId, Value};

/// Past this many properties a transition shape builds a lookup table.
pub const TABLE_THRESHOLD: u32 = 8;
/// Adding a property beyond this count moves the object to dictionary mode.
pub const DICTIONARY_THRESHOLD: u32 = 64;
/// The always-valid cell of shapes without a prototype.
pub const STATIC_CELL: ValidityCellId = ValidityCellId(0);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PropertyFlags(u8);

impl PropertyFlags {
    pub const WRITABLE: u8 = 1 << 0;
    pub const ENUMERABLE: u8 = 1 << 1;
    pub const CONFIGURABLE: u8 = 1 << 2;
    pub const ACCESSOR: u8 = 1 << 3;
    /// A pending closure property or a deferred builtin method. The key and
    /// attributes are present, but the value must be materialized before a
    /// read or a cache fill.
    pub const AUTOINIT: u8 = 1 << 4;
    /// Writable, enumerable, configurable data property.
    pub const DEFAULT: PropertyFlags = PropertyFlags::data(true, true, true);

    pub const fn data(writable: bool, enumerable: bool, configurable: bool) -> Self {
        PropertyFlags(
            (writable as u8 * Self::WRITABLE)
                | (enumerable as u8 * Self::ENUMERABLE)
                | (configurable as u8 * Self::CONFIGURABLE),
        )
    }

    pub const fn accessor(enumerable: bool, configurable: bool) -> Self {
        PropertyFlags(
            Self::ACCESSOR
                | (enumerable as u8 * Self::ENUMERABLE)
                | (configurable as u8 * Self::CONFIGURABLE),
        )
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn has(self, flag: u8) -> bool {
        self.0 & flag != 0
    }

    pub const fn with(self, flag: u8) -> Self {
        PropertyFlags(self.0 | flag)
    }

    /// The slots a property with these flags occupies: two for an accessor
    /// (getter, then setter), one for a data property.
    pub const fn width(self) -> u32 {
        if self.has(Self::ACCESSOR) { 2 } else { 1 }
    }
}

impl fmt::Debug for PropertyFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let flag = |bit, name| if self.has(bit) { name } else { "-" };
        write!(
            f,
            "{}{}{}{}{}",
            flag(Self::AUTOINIT, "i"),
            flag(Self::ACCESSOR, "a"),
            flag(Self::WRITABLE, "w"),
            flag(Self::ENUMERABLE, "e"),
            flag(Self::CONFIGURABLE, "c")
        )
    }
}

/// Most non-leaf shapes have a single child. Keep that edge in the
/// shape, allocate four slots on branching and use a map beyond that.
/// Entries are weak: the collector drops those whose child died.
#[derive(Default)]
pub enum Transitions {
    #[default]
    None,
    One(PropertyKey, PropertyFlags, ShapeId),
    Small(u8, Box<[Transition; SMALL_TRANSITIONS]>),
    Map(Box<FxHashMap<(PropertyKey, PropertyFlags), ShapeId>>),
}

type Transition = (PropertyKey, PropertyFlags, ShapeId);
const SMALL_TRANSITIONS: usize = 4;

impl Transitions {
    #[inline]
    pub fn find(&self, key: PropertyKey, flags: PropertyFlags) -> Option<ShapeId> {
        match self {
            Transitions::None => None,
            Transitions::One(k, f, child) => (*k == key && *f == flags).then_some(*child),
            Transitions::Small(len, entries) => entries[..*len as usize]
                .iter()
                .find(|(entry_key, entry_flags, _)| *entry_key == key && *entry_flags == flags)
                .map(|entry| entry.2),
            Transitions::Map(map) => map.get(&(key, flags)).copied(),
        }
    }

    pub(crate) fn owned_bytes(&self) -> usize {
        match self {
            Self::None | Self::One(..) => 0,
            Self::Small(_, entries) => size_of_val(&**entries),
            Self::Map(map) => size_of_val(&**map) + map.allocation_size(),
        }
    }

    /// Outgoing edges are weak hints. When there is no room to cache
    /// another one the child still describes the object completely.
    fn insert(&mut self, key: PropertyKey, flags: PropertyFlags, child: ShapeId, room: usize) {
        let entry = (key, flags, child);
        match self {
            Self::None => *self = Self::One(key, flags, child),
            Self::One(k, f, first) => {
                if size_of::<[Transition; SMALL_TRANSITIONS]>() <= room {
                    let mut entries = Box::new([entry; SMALL_TRANSITIONS]);
                    entries[0] = (*k, *f, *first);
                    *self = Self::Small(2, entries);
                }
            }
            Self::Small(len, entries) if (*len as usize) < SMALL_TRANSITIONS => {
                entries[*len as usize] = entry;
                *len += 1;
            }
            Self::Small(_, entries) => {
                let mut map = FxHashMap::default();
                if map.try_reserve(entries.len() + 1).is_err()
                    || size_of_val(&map) + map.allocation_size()
                        > room.saturating_add(size_of_val(&**entries))
                {
                    return;
                }
                map.extend(entries.iter().map(|&(k, f, c)| ((k, f), c)));
                map.insert((key, flags), child);
                *self = Self::Map(Box::new(map));
            }
            Self::Map(map) => {
                if let Ok(growth) = MapGrowth::for_insert(map)
                    && growth.bytes <= room
                {
                    growth.apply(map);
                    map.insert((key, flags), child);
                }
            }
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(ShapeId) -> bool) {
        match self {
            Transitions::None => {}
            Transitions::One(_, _, child) => {
                if !keep(*child) {
                    *self = Self::None;
                }
            }
            Transitions::Small(len, entries) => {
                let mut live = 0;
                for index in 0..*len as usize {
                    if keep(entries[index].2) {
                        entries[live] = entries[index];
                        live += 1;
                    }
                }
                if live == 0 {
                    *self = Self::None;
                } else if live == 1 {
                    let (key, flags, child) = entries[0];
                    *self = Self::One(key, flags, child);
                } else {
                    *len = live as u8;
                }
            }
            Transitions::Map(map) => {
                map.retain(|_, child| keep(*child));
                if map.len() <= 1 {
                    *self = match map.iter().next() {
                        Some((&(key, flags), &child)) => Self::One(key, flags, child),
                        None => Self::None,
                    };
                }
            }
        }
    }

    /// The child shapes.
    pub fn children(&self) -> impl Iterator<Item = ShapeId> + '_ {
        let (one, entries, map) = match self {
            Transitions::None => (None, &[][..], None),
            Transitions::One(_, _, child) => (Some(*child), &[][..], None),
            Transitions::Small(len, entries) => (None, &entries[..*len as usize], None),
            Transitions::Map(map) => (None, &[][..], Some(map)),
        };
        let mapped = map.into_iter().flat_map(|map| map.values().copied());
        one.into_iter()
            .chain(entries.iter().map(|entry| entry.2))
            .chain(mapped)
    }

    pub fn len(&self) -> usize {
        match self {
            Transitions::None => 0,
            Transitions::One(..) => 1,
            Transitions::Small(len, _) => *len as usize,
            Transitions::Map(map) => map.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DictEntry {
    pub key: PropertyKey,
    pub flags: PropertyFlags,
    /// The value slot, or [`NONE`] for a deleted entry.
    pub slot: u32,
    /// Deferred builtin identifier. Lives in the padding beside the flags
    /// so separate runs of methods can share the same dictionary.
    method: Option<Native>,
}

const _: () = assert!(size_of::<DictEntry>() == 12);

impl DictEntry {
    /// An ordinary entry without a deferred builtin method.
    pub const fn new(key: PropertyKey, flags: PropertyFlags, slot: u32) -> Self {
        Self {
            key,
            flags,
            slot,
            method: None,
        }
    }
}

/// The unshared table of a dictionary-mode object.
#[derive(Default)]
pub struct Dictionary {
    map: FxHashMap<PropertyKey, u32>,
    entries: Vec<DictEntry>,
    /// Vacant slots form a stack of immediate indices terminated by EMPTY.
    /// Deleting a key never needs a separate allocation for a free list.
    free_head: Option<u32>,
    next_slot: u32,
    /// Whether this object has a prototype-chain validity cell registered in
    /// `Heap::prototypes` for inherited reads on a dictionary receiver.
    has_proto_cell: bool,
}

enum DictionaryEdit {
    Insert(PropertyFlags),
    /// Additional one-slot data properties.
    Batch(usize),
    Remove,
    Reslot(PropertyFlags),
}

impl Dictionary {
    fn from_entries(
        entries: Vec<(PropertyKey, PropertyFlags, u32)>,
        edit: &DictionaryEdit,
    ) -> Result<Self, HeapError> {
        let mut dictionary = Dictionary::default();
        let additional = match edit {
            DictionaryEdit::Insert(_) => 1,
            DictionaryEdit::Batch(count) => *count,
            _ => 0,
        };
        let capacity = entries.len() + additional;
        dictionary
            .map
            .try_reserve(capacity)
            .map_err(|_| HeapError::OutOfMemory)?;
        dictionary
            .entries
            .try_reserve_exact(capacity)
            .map_err(|_| HeapError::OutOfMemory)?;
        for (key, flags, slot) in entries {
            dictionary.map.insert(key, dictionary.entries.len() as u32);
            dictionary.entries.push(DictEntry::new(key, flags, slot));
            dictionary.next_slot = dictionary.next_slot.max(slot + flags.width());
        }
        Ok(dictionary)
    }

    fn owned_bytes(&self) -> usize {
        size_of::<Self>()
            + self.map.allocation_size()
            + self.entries.capacity() * size_of::<DictEntry>()
    }

    #[inline]
    pub fn find(&self, key: PropertyKey) -> Option<(u32, PropertyFlags)> {
        let entry = &self.entries[*self.map.get(&key)? as usize];
        Some((entry.slot, entry.flags))
    }

    /// The slot the next insertion with `flags` will use. An accessor takes
    /// two fresh slots; a data property reuses a freed one first.
    fn next_slot(&self, flags: PropertyFlags) -> u32 {
        match self.free_head {
            Some(slot) if flags.width() == 1 => slot,
            _ => self.next_slot,
        }
    }

    fn release_slot(&mut self, values: &mut ValueHeap, slots: Range, slot: u32) {
        let next = self.free_head.replace(slot);
        values.set(
            slots,
            slot,
            next.map_or(Value::EMPTY, |index| Value::int32(index as i32)),
        );
    }

    fn insert(
        &mut self,
        key: PropertyKey,
        flags: PropertyFlags,
        values: &ValueHeap,
        slots: Range,
    ) -> u32 {
        let slot = self.next_slot(flags);
        if slot == self.next_slot {
            self.next_slot += flags.width();
        } else {
            let link = values.get(slots, slot);
            debug_assert!(link.is_empty() || link.as_int32().is_some());
            self.free_head = link.as_int32().map(|index| index as u32);
        }
        self.map.insert(key, self.entries.len() as u32);
        self.entries.push(DictEntry::new(key, flags, slot));
        slot
    }

    fn remove(&mut self, key: PropertyKey) -> Option<u32> {
        let index = self.map.remove(&key)?;
        let entry = &mut self.entries[index as usize];
        let slot = entry.slot;
        entry.slot = NONE;
        if self.entries.len() > 16 && self.entries.len() > 2 * self.map.len() {
            self.entries.retain(|entry| entry.slot != NONE);
            for (index, entry) in self.entries.iter().enumerate() {
                *self.map.get_mut(&entry.key).expect("live key") = index as u32;
            }
        }
        Some(slot)
    }

    /// Gives `key` new flags of a different width, keeping its place in the
    /// entry order: its old slots are freed and new ones taken. Returns the
    /// new slot.
    fn reslot(&mut self, key: PropertyKey, flags: PropertyFlags) -> Option<u32> {
        let index = *self.map.get(&key)? as usize;
        let old = self.entries[index];
        let slot = if flags.width() == 1 {
            old.slot + 1
        } else {
            self.next_slot += flags.width();
            self.next_slot - flags.width()
        };
        self.entries[index] = DictEntry::new(key, flags, slot);
        Some(slot)
    }

    fn set_flags(&mut self, key: PropertyKey, flags: PropertyFlags) -> bool {
        match self.map.get(&key) {
            Some(&index) => {
                let entry = &mut self.entries[index as usize];
                entry.flags = flags;
                if !flags.has(PropertyFlags::AUTOINIT) {
                    entry.method = None;
                }
                true
            }
            None => false,
        }
    }

    /// Live entries in insertion order.
    pub fn entries(&self) -> impl Iterator<Item = &DictEntry> {
        self.entries.iter().filter(|entry| entry.slot != NONE)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Moves the present keys of `front` to the start of the insertion
    /// order, in that order; the rest keep their relative order. Slots are
    /// unchanged.
    fn reorder(&mut self, front: &[PropertyKey]) {
        let mut entries = Vec::with_capacity(self.map.len());
        for &key in front {
            if let Some(index) = self.map.get_mut(&key)
                && *index != NONE
            {
                entries.push(self.entries[*index as usize]);
                *index = NONE;
            }
        }
        for entry in &self.entries {
            if entry.slot != NONE && !front.contains(&entry.key) {
                entries.push(*entry);
            }
        }
        self.map.clear();
        for (index, entry) in entries.iter().enumerate() {
            self.map.insert(entry.key, index as u32);
        }
        self.entries = entries;
    }
}

#[non_exhaustive]
pub struct Shape {
    /// Transition-tree parent; `None` for roots and dictionary shapes.
    pub parent: Option<ShapeId>,
    /// The property this node adds (meaningless when `count == 0`).
    pub key: PropertyKey,
    pub flags: PropertyFlags,
    pub slot: u32,
    /// Properties up to and including this node.
    pub count: u32,
    /// Slots used up to and including this node: `count` plus one per
    /// accessor, whose getter and setter take two.
    pub width: u32,
    pub prototype: Option<ObjectId>,
    pub kind: ObjectKind,
    /// Packed transition-subtree summary (stored in existing padding, 0 extra
    /// bytes): bits 0..7 hold the maximum `width` (clamped to 127) seen in
    /// this shape or any descendant transition shape; bit 7 (`SUBTREE_BRANCHED`)
    /// is set once this shape or any descendant has branched (>1 outgoing edge).
    pub(crate) subtree_meta: u8,
    pub transitions: Transitions,
    /// Key → (slot, flags), built on the first lookup past
    /// [`TABLE_THRESHOLD`] properties.
    pub table: OnceCell<Box<FxHashMap<PropertyKey, (u32, PropertyFlags)>>>,
    /// The prototype's validity cell as last seen, or [`NONE`].
    pub validity: ValidityCellId,
    pub dictionary: Option<Box<Dictionary>>,
}

impl Shape {
    fn root(prototype: Option<ObjectId>, kind: ObjectKind) -> Self {
        Shape {
            parent: None,
            key: PropertyKey::index(0).unwrap(),
            flags: PropertyFlags::DEFAULT,
            slot: NONE,
            count: 0,
            width: 0,
            prototype,
            kind,
            subtree_meta: 0,
            transitions: Transitions::None,
            table: OnceCell::new(),
            validity: ValidityCellId(NONE),
            dictionary: None,
        }
    }

    pub fn is_dictionary(&self) -> bool {
        self.dictionary.is_some()
    }

    /// Whether the lookup table has been built.
    pub fn has_table(&self) -> bool {
        self.table.get().is_some()
    }

    /// Maximum transition-tree width (clamped to 127) seen at or below this shape.
    #[inline]
    pub(crate) const fn subtree_max_width(&self) -> u32 {
        (self.subtree_meta & Self::SUBTREE_WIDTH_MASK) as u32
    }

    /// Whether this shape or any descendant has branched (>1 outgoing edge).
    #[inline]
    pub(crate) const fn subtree_branched(&self) -> bool {
        self.subtree_meta & Self::SUBTREE_BRANCHED != 0
    }

    pub(crate) const SUBTREE_WIDTH_MASK: u8 = 0x7F;
    pub(crate) const SUBTREE_BRANCHED: u8 = 0x80;
}

const _: () = assert!(size_of::<Shape>() <= 88);

impl Record for Shape {
    fn vacant() -> Self {
        Shape::root(None, ObjectKind::Free)
    }

    fn extra_bytes(&self) -> usize {
        self.dictionary
            .as_deref()
            .map_or(0, Dictionary::owned_bytes)
            + self.transitions.owned_bytes()
            + self
                .table
                .get()
                .map_or(0, |table| size_of_val(&**table) + table.allocation_size())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ValidityCell {
    pub valid: bool,
}

impl Record for ValidityCell {
    fn vacant() -> Self {
        ValidityCell { valid: false }
    }
}

/// Per-prototype bookkeeping. The table holding it is weak in its key and in
/// `dependents`; the collector prunes dead objects after marking.
#[derive(Default, Debug)]
pub struct PrototypeInfo {
    pub cell: Option<ValidityCellId>,
    /// Prototype objects whose `[[Prototype]]` is this object.
    pub dependents: Vec<ObjectId>,
}

impl Heap {
    // ---- shape construction (raw: callers have passed a safepoint) ----

    #[inline]
    pub(crate) fn root_shape(
        &mut self,
        prototype: Option<ObjectId>,
        kind: ObjectKind,
        need: &Need,
    ) -> ShapeId {
        let key = (prototype.map_or(NONE, |p| p.0), kind);
        if let Some((cached, shape)) = self.last_root
            && cached == key
        {
            return shape;
        }
        self.root_shape_slow(prototype, kind, key, need)
    }

    #[inline(never)]
    fn root_shape_slow(
        &mut self,
        prototype: Option<ObjectId>,
        kind: ObjectKind,
        key: (u32, ObjectKind),
        need: &Need,
    ) -> ShapeId {
        if let Some(&shape) = self.shape_roots.get(&key) {
            self.last_root = Some((key, shape));
            return shape;
        }
        if let Some(prototype) = prototype {
            self.ensure_prototype(prototype);
        }
        // Root sharing is optional. Keep the caller's whole reservation
        // available for the object, payload, value ranges and any replay.
        let cache = if self.shape_roots.len() < self.shape_roots.capacity() {
            true
        } else if let Ok(table) = MapGrowth::for_insert(&self.shape_roots)
            && (self.gc.limits.max_bytes == usize::MAX
                || table.bytes
                    <= self
                        .remaining_bytes()
                        .saturating_sub(self.growth_bytes(need))
                        .saturating_sub(need.extra))
        {
            table.apply(&mut self.shape_roots);
            true
        } else {
            false
        };
        let shape = ShapeId(
            self.shapes
                .alloc(Shape::root(prototype, kind), &mut self.gc.room),
        );
        if cache {
            self.shape_roots.insert(key, shape);
        }
        self.last_root = Some((key, shape));
        shape
    }

    pub(crate) fn dictionary_shape(
        &mut self,
        prototype: Option<ObjectId>,
        kind: ObjectKind,
        dictionary: Dictionary,
    ) -> ShapeId {
        if let Some(prototype) = prototype {
            self.ensure_prototype(prototype);
        }
        let mut shape = Shape::root(prototype, kind);
        shape.dictionary = Some(Box::new(dictionary));
        ShapeId(self.shapes.alloc(shape, &mut self.gc.room))
    }

    fn transition(
        &mut self,
        shape: ShapeId,
        key: PropertyKey,
        flags: PropertyFlags,
        remaining: usize,
    ) -> ShapeId {
        let parent = self.shapes.get(shape.0);
        if let Some(child) = parent.transitions.find(key, flags) {
            return child;
        }
        let mut child = Shape::root(parent.prototype, parent.kind);
        child.parent = Some(shape);
        child.key = key;
        child.flags = flags;
        child.slot = parent.width;
        child.count = parent.count + 1;
        child.width = parent.width + flags.width();
        child.subtree_meta = child.width.min(u32::from(Shape::SUBTREE_WIDTH_MASK)) as u8;
        let had_child = !parent.transitions.is_empty();
        let child = ShapeId(self.shapes.alloc(child, &mut self.gc.room));
        // A replay has already passed its safepoint for all the remaining
        // shapes. Never spend that reservation on a cache entry.
        let mut room = self.remaining_bytes();
        if room != usize::MAX {
            room = room.saturating_sub(self.shapes.growth_for(remaining, &self.gc.room));
        }
        let transitions = &mut self.shapes.get_mut(shape.0).transitions;
        let old = transitions.owned_bytes();
        transitions.insert(key, flags, child, room);
        let new = transitions.owned_bytes();
        self.shapes.adjust_extra(old, new);
        self.gc.room.take(new.saturating_sub(old));
        self.propagate_subtree_meta(shape, child, had_child);
        child
    }

    /// Propagates a new child shape's width and branching state up its parent
    /// chain. Runs only when a brand-new transition shape is allocated.
    #[cold]
    #[inline(never)]
    fn propagate_subtree_meta(
        &mut self,
        parent: ShapeId,
        child: ShapeId,
        branched_at_parent: bool,
    ) {
        let child_w = self
            .shapes
            .get(child.0)
            .width
            .min(u32::from(Shape::SUBTREE_WIDTH_MASK)) as u8;
        let mut cur = Some(parent);
        let mut child_branched = branched_at_parent;
        while let Some(id) = cur {
            let s = self.shapes.get_mut(id.0);
            let old = s.subtree_meta;
            let new_w = (old & Shape::SUBTREE_WIDTH_MASK).max(child_w);
            let new_b = (old & Shape::SUBTREE_BRANCHED)
                | if child_branched {
                    Shape::SUBTREE_BRANCHED
                } else {
                    0
                };
            let next_meta = new_b | new_w;
            if next_meta == old {
                break;
            }
            s.subtree_meta = next_meta;
            child_branched = new_b != 0;
            cur = s.parent;
        }
    }

    #[cold]
    fn build_table<'a>(
        &self,
        shape: &'a Shape,
    ) -> Option<&'a FxHashMap<PropertyKey, (u32, PropertyFlags)>> {
        let mut current = shape;
        let mut table = FxHashMap::default();
        let room = self.remaining_bytes();
        if room <= size_of_val(&table) {
            return None;
        }
        table.try_reserve(current.count as usize).ok()?;
        let bytes = size_of_val(&table) + table.allocation_size();
        if bytes > room {
            return None;
        }
        while current.count > 0 {
            table.insert(current.key, (current.slot, current.flags));
            current = self
                .shapes
                .get(current.parent.expect("non-root shape has a parent").0);
        }
        self.shapes.adjust_extra(0, bytes);
        Some(shape.table.get_or_init(|| Box::new(table)))
    }

    // Keep the fallible index build and its fallback walk off the small
    // shape path. Both paths must return the same entry at the cap.
    #[cold]
    fn first_indexed_lookup(
        &self,
        shape: &Shape,
        key: PropertyKey,
    ) -> Option<(u32, PropertyFlags)> {
        match self.build_table(shape) {
            Some(table) => table.get(&key).copied(),
            None => self.lookup_transition_chain(shape, key),
        }
    }

    /// Looks `key` up in one shape.
    #[inline]
    pub fn shape_lookup(&self, shape: ShapeId, key: PropertyKey) -> Option<(u32, PropertyFlags)> {
        let record = self.shapes.get(shape.0);
        if let Some(dictionary) = &record.dictionary {
            return dictionary.find(key);
        }
        if record.count > TABLE_THRESHOLD {
            return match record.table.get() {
                Some(table) => table.get(&key).copied(),
                None => self.first_indexed_lookup(record, key),
            };
        }
        self.lookup_transition_chain(record, key)
    }

    #[inline]
    fn lookup_transition_chain(
        &self,
        record: &Shape,
        key: PropertyKey,
    ) -> Option<(u32, PropertyFlags)> {
        let mut current = record;
        while current.count > 0 {
            if current.key == key {
                return Some((current.slot, current.flags));
            }
            current = self
                .shapes
                .get(current.parent.expect("non-root shape has a parent").0);
        }
        None
    }

    /// `(key, flags, slot)` of every property in insertion order.
    pub fn shape_entries(&self, shape: ShapeId) -> Vec<(PropertyKey, PropertyFlags, u32)> {
        let record = self.shapes.get(shape.0);
        if let Some(dictionary) = &record.dictionary {
            return dictionary
                .entries()
                .map(|entry| (entry.key, entry.flags, entry.slot))
                .collect();
        }
        let mut entries = Vec::with_capacity(record.count as usize);
        let mut current = record;
        while current.count > 0 {
            entries.push((current.key, current.flags, current.slot));
            current = self
                .shapes
                .get(current.parent.expect("non-root shape has a parent").0);
        }
        entries.reverse();
        entries
    }

    pub fn shape(&self, shape: ShapeId) -> &Shape {
        self.shapes.get(shape.0)
    }

    pub(crate) fn prototype_of_shape(&self, shape: ShapeId) -> Option<ObjectId> {
        self.shapes.get(shape.0).prototype
    }

    pub fn shape_of(&self, object: ObjectId) -> ShapeId {
        self.objects.get(object.0).shape
    }

    pub fn is_dictionary(&self, object: ObjectId) -> bool {
        self.objects.get(object.0).has(flags::DICTIONARY)
    }

    pub fn prototype_of(&self, object: ObjectId) -> Option<ObjectId> {
        self.shapes
            .get(self.objects.get(object.0).shape.0)
            .prototype
    }

    // ---- properties ----

    /// The slot and flags of an own named property.
    #[inline]
    pub fn lookup_own(&self, object: ObjectId, key: PropertyKey) -> Option<(u32, PropertyFlags)> {
        self.shape_lookup(self.objects.get(object.0).shape, key)
    }

    /// Reserve a batch of methods on a singleton builtin. Resolving one
    /// method changes one entry without replaying a chain of transitions.
    pub(crate) fn reserve_methods(
        &mut self,
        object: ObjectId,
        count: usize,
    ) -> Result<(), HeapError> {
        self.prepare_dictionary(
            object,
            DictionaryEdit::Batch(count),
            &[Value::object(object)],
        )
    }

    pub(crate) fn add_pending_method(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
        method: Native,
    ) -> Result<(), HeapError> {
        debug_assert!(self.is_dictionary(object));
        self.dictionary_add(
            object,
            key,
            flags.with(PropertyFlags::AUTOINIT),
            [Value::UNDEFINED; 2],
        )?;
        let shape = self.shape_of(object);
        let dict = self.shapes.get_mut(shape.0).dictionary.as_mut().unwrap();
        let entry = dict.entries.last_mut().expect("the new method");
        debug_assert_eq!(entry.key, key);
        entry.method = Some(method);
        Ok(())
    }

    /// Release spare entry capacity left after the last constant or
    /// constructor link was installed alongside the method list.
    pub(crate) fn trim_method_tables(&mut self) {
        let mut released = 0;
        for index in 0..self.shapes.slot_count() as u32 {
            if self.shapes.is_live(index)
                && let Some(dict) = self.shapes.get_mut(index).dictionary.as_mut()
                && dict.entries.iter().any(|e| e.method.is_some())
            {
                let old = dict.entries.capacity();
                dict.entries.shrink_to_fit();
                released += (old - dict.entries.capacity()) * size_of::<DictEntry>();
            }
        }
        self.shapes.adjust_extra(released, 0);
    }

    pub(crate) fn pending_method(&self, object: ObjectId, key: PropertyKey) -> Option<Native> {
        let dict = self.shape(self.shape_of(object)).dictionary.as_ref()?;
        dict.entries[*dict.map.get(&key)? as usize].method
    }

    /// Whether `object` is a pending closure: a function whose shape has more
    /// slots than its range, the `AUTOINIT` entries of
    /// [`Heap::pending_closure_shape`] not yet materialized.
    #[inline(always)]
    pub fn is_pending_closure(&self, object: ObjectId) -> bool {
        let header = self.objects.get(object.0);
        header.kind == ObjectKind::Function
            && header.slots().len < self.shapes.get(header.shape.0).width
    }

    /// Gives a new closure, allocated with no slots, the shape reached from
    /// the root for its prototype by adding `entries` with the `AUTOINIT`
    /// flag: its keys and attributes without their values. Returns the shape.
    pub(crate) fn pending_closure_shape(
        &mut self,
        function: ObjectId,
        entries: &[(PropertyKey, PropertyFlags)],
    ) -> Result<ShapeId, HeapError> {
        debug_assert_eq!(self.objects.get(function.0).slots().len, 0);
        let need = Need {
            shapes: entries.len() + 1,
            ..Need::default()
        };
        self.safepoint(&need, &[Value::object(function)])?;
        let mut shape = self.root_shape(self.prototype_of(function), ObjectKind::Function, &need);
        for (index, &(key, flags)) in entries.iter().enumerate() {
            shape = self.transition(
                shape,
                key,
                flags.with(PropertyFlags::AUTOINIT),
                entries.len() - index - 1,
            );
        }
        self.objects.get_mut(function.0).shape = shape;
        Ok(shape)
    }

    /// Prepare the slots and the entire chain before replacing AUTOINIT.
    /// The pending shape, its parent chain and any cached shape are roots.
    pub(crate) fn unpend_closure(
        &mut self,
        function: ObjectId,
        cached: Option<ShapeId>,
        values: &[Value],
    ) -> Result<ShapeId, HeapError> {
        debug_assert!(self.is_pending_closure(function));
        let count = values.len();
        let need = Need {
            shapes: if cached.is_some() { 0 } else { count },
            values: [count as u32, 0],
            ..Need::default()
        };
        self.roots.stack.push(Value::object(function));
        let result = self.safepoint(&need, values);
        self.roots.stack.pop_one();
        result?;
        let slots = self.values.alloc_slots(count as u32, &mut self.gc.room);
        let shape = cached.unwrap_or_else(|| {
            // A closure has length, name and optionally prototype. Walk
            // back to its existing root, then replay with ordinary flags.
            let mut shape = self.shape_of(function);
            let mut path = [shape; 3];
            for child in path[..count].iter_mut().rev() {
                *child = shape;
                shape = self.shape(shape).parent.expect("pending closure entry");
            }
            for (i, &child) in path[..count].iter().enumerate() {
                let entry = self.shape(child);
                let flags = PropertyFlags(entry.flags.bits() & !PropertyFlags::AUTOINIT);
                shape = self.transition(shape, entry.key, flags, count - i - 1);
            }
            shape
        });
        self.objects.get_mut(function.0).set_slots(slots);
        self.apply_closure_shape(function, shape, values);
        if self.header(function).has(flags::USED_AS_PROTOTYPE) {
            self.invalidate(function);
        }
        Ok(shape)
    }

    /// `values[start + slot]`: one header load, one value load.
    #[inline]
    #[track_caller]
    pub fn get_slot(&self, object: ObjectId, slot: u32) -> Value {
        let header = self.objects.get(object.0);
        debug_assert!(
            slot < header.slots().len,
            "slot {slot} outside the object's range"
        );
        self.values.get_at(header.slots_start + slot)
    }

    #[inline]
    #[track_caller]
    pub fn set_slot(&mut self, object: ObjectId, slot: u32, value: Value) {
        let header = self.objects.get(object.0);
        debug_assert!(
            slot < header.slots().len,
            "slot {slot} outside the object's range"
        );
        self.values.set_at(header.slots_start + slot, value);
    }

    /// The first stored slot of a named property, following the prototype
    /// chain. Use [`crate::Runtime::get`] to resolve lazy methods, pending
    /// closure properties and accessors.
    pub fn get_property(&self, object: ObjectId, key: PropertyKey) -> Option<Value> {
        let mut current = object;
        loop {
            if let Some((slot, _)) = self.lookup_own(current, key) {
                return Some(self.get_slot(current, slot));
            }
            current = self.prototype_of(current)?;
        }
    }

    /// Adds a new own data property. `DuplicateKey` if it already exists.
    #[inline]
    pub fn add_property(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
        value: Value,
    ) -> Result<(), HeapError> {
        debug_assert!(!flags.has(PropertyFlags::ACCESSOR), "add_accessor");
        self.add_slots(object, key, flags, [value, Value::UNDEFINED])
    }

    /// Adds a new own accessor property: `getter` and `setter` take two
    /// consecutive slots, `undefined` for an absent half. `lookup_own`
    /// reports the getter's slot.
    pub fn add_accessor(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
        getter: Value,
        setter: Value,
    ) -> Result<(), HeapError> {
        debug_assert!(flags.has(PropertyFlags::ACCESSOR));
        self.add_slots(object, key, flags, [getter, setter])
    }

    #[inline]
    fn add_slots(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
        values: [Value; 2],
    ) -> Result<(), HeapError> {
        if let KeyKind::Index(_) = key.kind() {
            self.note_prototype_index(object);
        }
        // Fast path: a known transition and free slots. A transition for
        // `key` proves the current shape lacks it (shapes are immutable), so
        // no duplicate check, and nothing is allocated.
        let header = self.objects.get(object.0);
        if !header.has(flags::DICTIONARY) {
            let slots = header.slots();
            let shape = self.shapes.get(header.shape.0);
            let width = shape.width;
            if width + flags.width() <= slots.len
                && let Some(next) = shape.transitions.find(key, flags)
            {
                let header = self.objects.get_mut(object.0);
                header.shape = next;
                let prototype = header.has(flags::USED_AS_PROTOTYPE);
                self.values.set_at(slots.start + width, values[0]);
                if flags.width() == 2 {
                    self.values.set_at(slots.start + width + 1, values[1]);
                }
                if prototype {
                    self.invalidate(object);
                }
                return Ok(());
            }
        }
        self.add_property_slow(object, key, flags, values)
    }

    #[inline(never)]
    fn add_property_slow(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
        values: [Value; 2],
    ) -> Result<(), HeapError> {
        debug_assert!(!self.is_pending_closure(object), "a pending closure");
        let header = *self.objects.get(object.0);
        if header.has(flags::DICTIONARY) {
            return self.dictionary_add(object, key, flags, values);
        }
        let shape = self.shapes.get(header.shape.0);
        let (count, width) = (shape.count, shape.width);
        let known = shape.transitions.find(key, flags);
        // A known transition proves the key is absent. Otherwise reuse a
        // table or walk at most DICTIONARY_THRESHOLD entries, so growing an
        // object doesn't build a table for every intermediate shape.
        if known.is_none() {
            let duplicate = match shape.table.get() {
                Some(table) => table.contains_key(&key),
                None => self.lookup_transition_chain(shape, key).is_some(),
            };
            if duplicate {
                return Err(HeapError::DuplicateKey);
            }
        }
        let keep = [Value::object(object), key.to_value(), values[0], values[1]];
        if count >= DICTIONARY_THRESHOLD {
            return self.dictionary_add(object, key, flags, values);
        }
        let slots = header.slots();
        let needed = width + flags.width();
        let grow = needed > slots.len;
        let new_len = (slots.len * 2).max(needed).max(4);
        let collections = self.gc.stats.collections;
        if grow || known.is_none() {
            let need = Need {
                shapes: 1,
                values: [if grow { new_len } else { 0 }, 0],
                ..Need::default()
            };
            self.safepoint(&need, &keep)?;
        }
        // The object was rooted, so its shape and ranges are unchanged. A
        // known child is reused only if no collection ran: it is reachable
        // only through the weak transition and may have died.
        let mut slots = slots;
        if grow {
            slots = self.values.grow_slots(slots, new_len, &mut self.gc.room);
            let h = self.objects.get(object.0);
            if h.kind == ObjectKind::Ordinary && h.payload != NONE {
                self.mark_construct_grew(object);
            }
        }
        let next = match known {
            Some(child) if self.gc.stats.collections == collections => child,
            _ => self.transition(header.shape, key, flags, 0),
        };
        let header = self.objects.get_mut(object.0);
        header.shape = next;
        header.set_slots(slots);
        let prototype = header.has(flags::USED_AS_PROTOTYPE);
        self.values.set(slots, width, values[0]);
        if flags.width() == 2 {
            self.values.set(slots, width + 1, values[1]);
        }
        if prototype {
            self.invalidate(object);
        }
        Ok(())
    }

    /// Reserve a dense-to-sparse conversion as one operation. Publishing
    /// just a prefix would leave the same keys in both representations
    /// after an error, and even a retry could then hit DuplicateKey.
    pub(crate) fn copy_elements_to_slots(
        &mut self,
        object: ObjectId,
        limit: u32,
    ) -> Result<(), HeapError> {
        let header = *self.header(object);
        let elements = header.elements();
        let shape = self.shape(header.shape);
        let mut count = 0;
        for index in 0..limit {
            if self.values.get(elements, index).is_empty() {
                continue;
            }
            let key = PropertyKey::index(index).ok_or(HeapError::OutOfMemory)?;
            let present = match &shape.dictionary {
                Some(dict) => dict.find(key),
                None => self.lookup_transition_chain(shape, key),
            };
            if present.is_some() {
                return Err(HeapError::DuplicateKey);
            }
            count += 1;
        }
        if count == 0 {
            return Ok(());
        }
        let keep = [Value::object(object)];
        let dictionary = shape.dictionary.is_some() || shape.count + count > DICTIONARY_THRESHOLD;
        let mut width = shape.width;
        if dictionary {
            self.prepare_dictionary(object, DictionaryEdit::Batch(count as usize), &keep)?;
        } else {
            let slots = header.slots();
            let end = width + count;
            let need = Need {
                shapes: count as usize,
                values: [if end > slots.len { end.max(4) } else { 0 }, 0],
                ..Need::default()
            };
            self.safepoint(&need, &keep)?;
            if end > slots.len {
                let slots = self.values.grow_slots(slots, end.max(4), &mut self.gc.room);
                let h = self.objects.get_mut(object.0);
                h.set_slots(slots);
                if h.kind == ObjectKind::Ordinary && h.payload != NONE {
                    self.mark_construct_grew(object);
                }
            }
        }

        // No safepoint below. Dense values remained rooted throughout.
        let header = *self.header(object);
        let slots = header.slots();
        let mut shape = header.shape;
        for index in 0..limit {
            let value = self.values.get(elements, index);
            if value.is_empty() {
                continue;
            }
            let key = PropertyKey::index(index).expect("checked index");
            count -= 1;
            let slot = if dictionary {
                let dict = self.shapes.get_mut(shape.0).dictionary.as_mut().unwrap();
                dict.insert(key, PropertyFlags::DEFAULT, &self.values, slots)
            } else {
                shape = self.transition(shape, key, PropertyFlags::DEFAULT, count as usize);
                let slot = width;
                width += 1;
                slot
            };
            self.values.set(slots, slot, value);
        }
        self.objects.get_mut(object.0).shape = shape;
        self.dictionary_changed(object);
        if header.has(flags::USED_AS_PROTOTYPE) {
            self.note_prototype_index(object);
            self.invalidate(object);
        }
        Ok(())
    }

    fn dictionary_add(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
        values: [Value; 2],
    ) -> Result<(), HeapError> {
        if let Some(dictionary) = &self.shape(self.shape_of(object)).dictionary
            && dictionary.find(key).is_some()
        {
            return Err(HeapError::DuplicateKey);
        }
        let keep = [Value::object(object), key.to_value(), values[0], values[1]];
        self.prepare_dictionary(object, DictionaryEdit::Insert(flags), &keep)?;
        let header = *self.objects.get(object.0);
        let slots = header.slots();
        let dictionary = self
            .shapes
            .get_mut(header.shape.0)
            .dictionary
            .as_deref_mut()
            .expect("dictionary shape");
        let slot = dictionary.insert(key, flags, &self.values, slots);
        self.values.set(slots, slot, values[0]);
        if flags.width() == 2 {
            self.values.set(slots, slot + 1, values[1]);
        }
        self.dictionary_changed(object);
        if header.has(flags::USED_AS_PROTOTYPE) {
            self.invalidate(object);
        }
        Ok(())
    }

    /// Invalidates any cached dictionary validity cells (own and
    /// prototype-read) and bumps the global generation when `object` is the
    /// global object: an insert, remove, reorder or reflag of a dictionary can
    /// move a slot, change flags, or shadow an inherited property.
    #[inline]
    fn dictionary_changed(&mut self, object: ObjectId) {
        let header = *self.objects.get(object.0);
        let shape = self.shapes.get_mut(header.shape.0);
        if shape.validity.0 != NONE {
            let cell = shape.validity;
            shape.validity = ValidityCellId(NONE);
            self.cells.get_mut(cell.0).valid = false;
        }
        let invalidate_proto = shape
            .dictionary
            .as_deref_mut()
            .is_some_and(|dict| core::mem::replace(&mut dict.has_proto_cell, false));
        if invalidate_proto {
            self.invalidate(object);
        }
        if header.kind == ObjectKind::GlobalObject {
            self.bump_global_generation();
        }
    }

    /// Admit conversion, keys, holes and value slots together. The original
    /// shape and descriptor remain usable until every reservation succeeds.
    /// `keep` includes the receiver and any uninstalled keys and values.
    fn prepare_dictionary(
        &mut self,
        object: ObjectId,
        edit: DictionaryEdit,
        keep: &[Value],
    ) -> Result<(), HeapError> {
        debug_assert!(!self.is_pending_closure(object));
        let header = *self.objects.get(object.0);
        let shape = self.shapes.get(header.shape.0);
        let (prototype, kind) = (shape.prototype, shape.kind);
        let mut fresh = if shape.dictionary.is_none() {
            Some(Dictionary::from_entries(
                self.shape_entries(header.shape),
                &edit,
            )?)
        } else {
            None
        };
        let dict = shape.dictionary.as_deref().or(fresh.as_ref()).unwrap();
        let slots = header.slots();
        let end = match edit {
            DictionaryEdit::Batch(count) => {
                let mut free = dict.free_head;
                let mut extra = count as u32;
                while let Some(slot) = free
                    && extra != 0
                {
                    extra -= 1;
                    free = self.values.get(slots, slot).as_int32().map(|n| n as u32);
                }
                dict.next_slot
                    .checked_add(extra)
                    .ok_or(HeapError::OutOfMemory)?
            }
            DictionaryEdit::Insert(flags) => dict.next_slot(flags) + flags.width(),
            DictionaryEdit::Reslot(flags) if flags.width() == 2 => dict.next_slot + 2,
            _ => 0,
        };
        let insert = match edit {
            DictionaryEdit::Insert(_) => 1,
            DictionaryEdit::Batch(count) => count,
            _ => 0,
        };
        let new_len = if end > slots.len {
            (slots.len * 2).max(end).max(4)
        } else {
            0
        };
        let entries = Growth::for_len(&dict.entries, dict.entries.len() + insert);
        let map = if insert > dict.map.capacity() - dict.map.len() {
            Some(MapGrowth::for_more(&dict.map, insert)?)
        } else {
            None
        };
        if fresh.is_none() && new_len == 0 && entries.bytes == 0 && map.is_none() {
            return Ok(());
        }
        let extra = fresh.as_ref().map_or(0, Dictionary::owned_bytes)
            + entries.bytes
            + map.as_ref().map_or(0, |m| m.bytes);
        let need = Need {
            shapes: usize::from(fresh.is_some()),
            values: [new_len, 0],
            extra,
            ..Need::default()
        };
        self.safepoint(&need, keep)?;
        let dict = match &mut fresh {
            Some(dict) => dict,
            None => self
                .shapes
                .get_mut(header.shape.0)
                .dictionary
                .as_deref_mut()
                .unwrap(),
        };
        let old = dict.owned_bytes();
        entries.reserve(&mut dict.entries)?;
        if let Some(map) = map {
            map.apply(&mut dict.map);
        }
        let new = dict.owned_bytes();
        let converted = fresh.is_some();
        if let Some(dict) = fresh {
            let shape = self.dictionary_shape(prototype, kind, dict);
            let header = self.objects.get_mut(object.0);
            header.shape = shape;
            header.flags |= flags::DICTIONARY;
        } else {
            self.shapes.adjust_extra(old, new);
        }
        if new_len != 0 {
            let slots = self.values.grow_slots(slots, new_len, &mut self.gc.room);
            self.objects.get_mut(object.0).set_slots(slots);
        }
        if converted || new_len != 0 {
            let h = self.objects.get(object.0);
            if h.kind == ObjectKind::Ordinary && h.payload != NONE {
                self.mark_construct_grew(object);
            }
        }
        Ok(())
    }

    /// Associates an active ordinary constructor receiver with its frame index
    /// in `vm.frames` (using the otherwise unused `Ordinary` header `payload`
    /// field) so growth/dictionary wake-up is O(1) with zero stack scanning.
    #[inline]
    pub(crate) fn set_construct_frame_index(&mut self, object: ObjectId, frame_index: u32) {
        let header = self.objects.get_mut(object.0);
        if header.kind == ObjectKind::Ordinary {
            header.payload = frame_index;
        }
    }

    /// Clears the active constructor frame tag when the constructor exits or
    /// unwinds.
    #[inline]
    pub(crate) fn clear_construct_frame_index(&mut self, object: ObjectId) {
        let header = self.objects.get_mut(object.0);
        if header.kind == ObjectKind::Ordinary {
            header.payload = NONE;
        }
    }

    /// Marks the active `CONSTRUCT` frame owning `object` in O(1) time via the
    /// frame index stored in `object`'s ordinary `payload` field. Unrelated
    /// objects have `payload == NONE` and never call this function.
    #[cold]
    #[inline(never)]
    fn mark_construct_grew(&mut self, object: ObjectId) {
        let idx = self.objects.get(object.0).payload as usize;
        if let Some(frame) = self.vm.frames.get_mut(idx)
            && frame.flags & crate::vm::frame_flags::CONSTRUCT != 0
            && self.vm.registers.get(frame.base as usize).copied() == Some(Value::object(object))
        {
            frame.flags |= crate::vm::frame_flags::CONSTRUCT_GREW;
        } else {
            // Stale tag (e.g. receiver escaped before an unhandled throw); clear once.
            self.objects.get_mut(object.0).payload = NONE;
        }
    }

    /// Moves the own properties `front` names to the start of a dictionary
    /// object's key order, in that order (realm setup: the global object's
    /// order is QuickJS's, not the install order). Values keep their slots.
    pub fn reorder_dictionary(&mut self, object: ObjectId, front: &[PropertyKey]) {
        let header = *self.objects.get(object.0);
        debug_assert!(header.has(flags::DICTIONARY), "a dictionary object");
        if let Some(dictionary) = self
            .shapes
            .get_mut(header.shape.0)
            .dictionary
            .as_deref_mut()
        {
            let old = dictionary.owned_bytes();
            dictionary.reorder(front);
            let new = dictionary.owned_bytes();
            self.shapes.adjust_extra(old, new);
            self.dictionary_changed(object);
        }
    }

    /// Deletes an own property; returns whether it existed. The object enters
    /// dictionary mode.
    pub fn delete_property(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
    ) -> Result<bool, HeapError> {
        let Some((_, flags)) = self.lookup_own(object, key) else {
            return Ok(false);
        };
        if !self.is_dictionary(object) {
            self.prepare_dictionary(object, DictionaryEdit::Remove, &[Value::object(object)])?;
        }
        let header = *self.objects.get(object.0);
        let dictionary = self
            .shapes
            .get_mut(header.shape.0)
            .dictionary
            .as_deref_mut()
            .expect("dictionary shape");
        let slot = dictionary.remove(key).expect("present key");
        for slot in slot..slot + flags.width() {
            dictionary.release_slot(&mut self.values, header.slots(), slot);
        }
        self.dictionary_changed(object);
        if header.has(flags::USED_AS_PROTOTYPE) {
            self.invalidate(object);
        }
        Ok(true)
    }

    /// Changes the flags of an own property, keeping its slot. Returns whether
    /// the property exists.
    pub fn set_property_flags(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
    ) -> Result<bool, HeapError> {
        let Some((_, old)) = self.lookup_own(object, key) else {
            return Ok(false);
        };
        if old == flags {
            return Ok(true);
        }
        debug_assert!(!self.is_pending_closure(object), "a pending closure");
        debug_assert_eq!(old.width(), flags.width(), "a data/accessor change");
        let header = *self.objects.get(object.0);
        if header.has(flags::DICTIONARY) {
            let dictionary = self
                .shapes
                .get_mut(header.shape.0)
                .dictionary
                .as_deref_mut()
                .expect("dictionary shape");
            dictionary.set_flags(key, flags);
            self.dictionary_changed(object);
        } else {
            let mut entries = self.shape_entries(header.shape);
            for entry in &mut entries {
                if entry.0 == key {
                    entry.1 = flags;
                }
            }
            let prototype = self.prototype_of(object);
            self.replay_shape(object, prototype, &entries)?;
        }
        if header.has(flags::USED_AS_PROTOTYPE) {
            self.invalidate(object);
        }
        Ok(true)
    }

    /// Replaces an own property's flags and values, keeping its place in the
    /// key order. A change between data and accessor moves the object to
    /// dictionary mode. `values` are rooted for the call.
    pub fn reshape_property(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        flags: PropertyFlags,
        values: [Value; 2],
    ) -> Result<(), HeapError> {
        let (old_slot, old) = self.lookup_own(object, key).expect("an own property");
        let mark = self.roots.stack.mark();
        self.roots.stack.push(values[0]);
        self.roots.stack.push(values[1]);
        let result = (|| {
            let slot = if old.width() == flags.width() {
                self.set_property_flags(object, key, flags)?;
                old_slot
            } else {
                self.prepare_dictionary(
                    object,
                    DictionaryEdit::Reslot(flags),
                    &[Value::object(object)],
                )?;
                let header = *self.objects.get(object.0);
                let dictionary = self
                    .shapes
                    .get_mut(header.shape.0)
                    .dictionary
                    .as_deref_mut()
                    .expect("dictionary shape");
                let slot = dictionary.reslot(key, flags).expect("present key");
                // A former setter's slot becomes the new data slot. Either
                // way only the first old slot joins the free list.
                dictionary.release_slot(&mut self.values, header.slots(), old_slot);
                self.dictionary_changed(object);
                if header.has(flags::USED_AS_PROTOTYPE) {
                    self.invalidate(object);
                }
                slot
            };
            self.set_slot(object, slot, values[0]);
            if flags.width() == 2 {
                self.set_slot(object, slot + 1, values[1]);
            }
            Ok(())
        })();
        self.roots.stack.truncate(mark);
        result
    }

    /// Gives a transition-tree object the shape reached from the root for
    /// `(prototype, kind)` by adding `entries` in order. Slots keep their
    /// positions.
    fn replay_shape(
        &mut self,
        object: ObjectId,
        prototype: Option<ObjectId>,
        entries: &[(PropertyKey, PropertyFlags, u32)],
    ) -> Result<(), HeapError> {
        let need = Need {
            shapes: entries.len() + 1,
            ..Need::default()
        };
        let proto_value = prototype.map_or(Value::UNDEFINED, Value::object);
        self.safepoint(&need, &[Value::object(object), proto_value])?;
        let kind = self.shapes.get(self.objects.get(object.0).shape.0).kind;
        let mut shape = self.root_shape(prototype, kind, &need);
        for (index, &(key, flags, slot)) in entries.iter().enumerate() {
            debug_assert_eq!(slot, self.shapes.get(shape.0).width);
            shape = self.transition(shape, key, flags, entries.len() - index - 1);
        }
        self.objects.get_mut(object.0).shape = shape;
        Ok(())
    }

    /// Sets `[[Prototype]]`. `PrototypeCycle` if `prototype` inherits from
    /// `object`.
    pub fn set_prototype(
        &mut self,
        object: ObjectId,
        prototype: Option<ObjectId>,
    ) -> Result<(), HeapError> {
        let old = self.prototype_of(object);
        if old == prototype {
            return Ok(());
        }
        let mut walk = prototype;
        while let Some(current) = walk {
            if current == object {
                return Err(HeapError::PrototypeCycle);
            }
            walk = self.prototype_of(current);
        }
        let header = *self.objects.get(object.0);
        if header.has(flags::DICTIONARY) {
            if let Some(prototype) = prototype {
                self.ensure_prototype(prototype);
            }
            let shape = self.shapes.get_mut(header.shape.0);
            shape.prototype = prototype;
            if shape.validity.0 != NONE {
                let cell = shape.validity;
                shape.validity = ValidityCellId(NONE);
                self.cells.get_mut(cell.0).valid = false;
            }
            if let Some(dict) = shape.dictionary.as_deref_mut() {
                dict.has_proto_cell = false;
            }
        } else {
            let entries = self.shape_entries(header.shape);
            self.replay_shape(object, prototype, &entries)?;
        }
        if header.has(flags::USED_AS_PROTOTYPE) || self.prototypes.contains_key(&object) {
            if let Some(old) = old
                && let Some(info) = self.prototypes.get_mut(&old)
            {
                info.dependents.retain(|&dependent| dependent != object);
            }
            // No cache on this subtree can survive the change. Register
            // the path through the new parent on its next guarded lookup.
            self.forget_chain(object);
        }
        Ok(())
    }

    /// Own keys in `[[OwnPropertyKeys]]` order: array indices ascending
    /// (elements and named), then strings, then symbols, each in insertion
    /// order. Private names are hidden.
    pub fn own_keys(&self, object: ObjectId) -> Vec<PropertyKey> {
        let header = self.objects.get(object.0);
        let mut indices = Vec::new();
        let elements = header.elements();
        let element_count = if header.kind == ObjectKind::Array {
            header.payload.min(elements.len)
        } else {
            elements.len
        };
        for index in 0..element_count {
            if !self.values.get(elements, index).is_empty()
                && let Some(key) = PropertyKey::index(index)
            {
                indices.push((index, key));
            }
        }
        let mut strings = Vec::new();
        let mut symbols = Vec::new();
        for (key, _, _) in self.shape_entries(header.shape) {
            match key.kind() {
                KeyKind::Index(index) => indices.push((index, key)),
                KeyKind::String(id) => match self.strings.get(id.0).array_index {
                    NONE => strings.push(key),
                    index => indices.push((index, key)),
                },
                KeyKind::Symbol(id) => {
                    if !self.symbols.get(id.0).private {
                        symbols.push(key);
                    }
                }
            }
        }
        indices.sort_by_key(|&(index, _)| index);
        indices
            .into_iter()
            .map(|(_, key)| key)
            .chain(strings)
            .chain(symbols)
            .collect()
    }

    /// Whether `object` has an element or a named property with an index
    /// key.
    fn has_index_property(&self, object: ObjectId) -> bool {
        let header = self.objects.get(object.0);
        let elements = header.elements();
        if self
            .values
            .slice(elements)
            .iter()
            .any(|value| !value.is_empty())
        {
            return true;
        }
        self.shape_entries(header.shape)
            .iter()
            .any(|(key, _, _)| match key.kind() {
                KeyKind::Index(_) => true,
                KeyKind::String(id) => self.strings.get(id.0).array_index != NONE,
                KeyKind::Symbol(_) => false,
            })
    }

    // ---- prototypes and validity cells ----

    /// Mark prototypes immediately for the indexed-write fast path. A
    /// dependency list is useful only once a cache guards this chain.
    pub(crate) fn ensure_prototype(&mut self, mut prototype: ObjectId) {
        loop {
            let header = self.objects.get_mut(prototype.0);
            if header.has(flags::USED_AS_PROTOTYPE) {
                return;
            }
            header.flags |= flags::USED_AS_PROTOTYPE;
            let kind = header.kind;
            if self.holes_writable
                && (kind.is_exotic()
                    || matches!(kind, ObjectKind::Arguments)
                    || self.has_index_property(prototype))
            {
                self.holes_writable = false;
            }
            let Some(parent) = self.prototype_of(prototype) else {
                return;
            };
            prototype = parent;
        }
    }

    /// Stage the missing suffix, then link it to a previously guarded
    /// ancestor. Failure leaves no partial dependency or validity cell.
    fn register_chain(&mut self, prototype: ObjectId, need: &Need) -> Result<(), HeapError> {
        let mut parent = Some(prototype);
        let mut path: Vec<(ObjectId, PrototypeInfo)> = Vec::new();
        while let Some(object) = parent
            && !self.prototypes.contains_key(&object)
        {
            let mut info = PrototypeInfo::default();
            if let Some(&(child, _)) = path.last() {
                info.dependents
                    .try_reserve_exact(1)
                    .map_err(|_| HeapError::OutOfMemory)?;
                info.dependents.push(child);
            }
            path.try_reserve(1).map_err(|_| HeapError::OutOfMemory)?;
            path.push((object, info));
            parent = self.prototype_of(object);
        }
        let Some(&(child, _)) = path.last() else {
            return Ok(());
        };
        let table = MapGrowth::for_more(&self.prototypes, path.len())?;
        let edge = parent.map(|id| {
            let list = &self.prototypes[&id].dependents;
            Growth::for_len(list, list.len() + 1)
        });
        let extra = (path.len() - 1) * size_of::<ObjectId>() + edge.map_or(0, |g| g.bytes);
        if self.gc.limits.max_bytes != usize::MAX
            && table.bytes + extra
                > self
                    .remaining_bytes()
                    .saturating_sub(self.growth_bytes(need))
        {
            return Err(HeapError::OutOfMemory);
        }
        if let (Some(parent), Some(edge)) = (parent, edge) {
            let list = &mut self.prototypes.get_mut(&parent).unwrap().dependents;
            edge.reserve(list)?;
            list.push(child);
        }
        self.dependent_bytes += extra;
        table.apply(&mut self.prototypes);
        self.prototypes.extend(path);
        Ok(())
    }

    fn forget_chain(&mut self, object: ObjectId) {
        if !self.prototypes.contains_key(&object) {
            return;
        }
        let mut work = vec![object];
        while let Some(current) = work.pop() {
            if let Some(info) = self.prototypes.remove(&current) {
                if let Some(cell) = info.cell {
                    self.cells.get_mut(cell.0).valid = false;
                }
                self.dependent_bytes -= info.dependents.capacity() * size_of::<ObjectId>();
                work.extend(info.dependents);
            }
        }
    }

    /// Clears the validity cell of `object` and of every prototype object that
    /// inherits from it.
    pub(crate) fn invalidate(&mut self, object: ObjectId) {
        if self.prototypes.is_empty() {
            return;
        }
        let mut work = vec![object];
        while let Some(current) = work.pop() {
            if let Some(info) = self.prototypes.get_mut(&current) {
                if let Some(cell) = info.cell.take() {
                    self.cells.get_mut(cell.0).valid = false;
                }
                work.extend_from_slice(&info.dependents);
            }
        }
    }

    /// The cell guarding `object`'s prototype chain: valid until any object on
    /// that chain changes. Allocates a fresh cell after an invalidation.
    pub fn validity_cell(&mut self, object: ObjectId) -> Result<ValidityCellId, HeapError> {
        let shape_id = self.objects.get(object.0).shape;
        let shape = self.shapes.get(shape_id.0);
        let Some(prototype) = shape.prototype else {
            return Ok(STATIC_CELL);
        };
        if shape.validity.0 != NONE && self.cells.get(shape.validity.0).valid {
            return Ok(shape.validity);
        }
        let cell = self.chain_cell_keeping(prototype, Value::object(object))?;
        // The object was rooted, so its shape is unchanged.
        self.shapes.get_mut(shape_id.0).validity = cell;
        Ok(cell)
    }

    /// The cell guarding own property slots of a dictionary-mode `object`:
    /// valid until `object`'s dictionary mutates or its prototype changes.
    /// Reuses `Shape::validity` on the unshared dictionary shape.
    pub(crate) fn dict_own_cell(&mut self, object: ObjectId) -> Result<ValidityCellId, HeapError> {
        debug_assert!(self.is_dictionary(object));
        let shape_id = self.objects.get(object.0).shape;
        let current = self.shapes.get(shape_id.0).validity;
        if current.0 != NONE && self.cells.get(current.0).valid {
            return Ok(current);
        }
        let need = Need {
            cells: 1,
            ..Need::default()
        };
        self.safepoint(&need, &[Value::object(object)])?;
        let cell = ValidityCellId(
            self.cells
                .alloc(ValidityCell { valid: true }, &mut self.gc.room),
        );
        self.gc.allocated = self.gc.allocated.saturating_add(size_of::<ValidityCell>());
        let shape_id = self.objects.get(object.0).shape;
        self.shapes.get_mut(shape_id.0).validity = cell;
        Ok(cell)
    }

    /// The cell guarding inherited property reads on a dictionary-mode
    /// `object`: valid until `object` mutates, changes prototype, or any
    /// object on its prototype chain changes. Registers `object` in
    /// `self.prototypes` without setting `USED_AS_PROTOTYPE` (so element-hole
    /// assumptions on prototypes are unaffected).
    pub(crate) fn dict_chain_cell(
        &mut self,
        object: ObjectId,
    ) -> Result<ValidityCellId, HeapError> {
        debug_assert!(self.is_dictionary(object));
        if let Some(prototype) = self.prototype_of(object) {
            self.ensure_prototype(prototype);
        }
        if let Some(cell) = self.prototypes.get(&object).and_then(|info| info.cell) {
            if let Some(dict) = self
                .shapes
                .get_mut(self.objects.get(object.0).shape.0)
                .dictionary
                .as_deref_mut()
            {
                dict.has_proto_cell = true;
            }
            return Ok(cell);
        }
        let need = Need {
            cells: 1,
            ..Need::default()
        };
        self.safepoint(&need, &[Value::object(object)])?;
        self.register_chain(object, &need)?;
        let cell = ValidityCellId(
            self.cells
                .alloc(ValidityCell { valid: true }, &mut self.gc.room),
        );
        self.gc.allocated = self.gc.allocated.saturating_add(size_of::<ValidityCell>());
        self.prototypes.get_mut(&object).unwrap().cell = Some(cell);
        if let Some(dict) = self
            .shapes
            .get_mut(self.objects.get(object.0).shape.0)
            .dictionary
            .as_deref_mut()
        {
            dict.has_proto_cell = true;
        }
        Ok(cell)
    }

    /// The cell guarding the chain that starts at `prototype`: valid until
    /// `prototype` or any object above it changes. It is the cell
    /// [`Heap::validity_cell`] gives an object whose prototype is `prototype`;
    /// the string-receiver cache uses it for `%String.prototype%`, which no
    /// object inherits from.
    pub fn chain_cell(&mut self, prototype: ObjectId) -> Result<ValidityCellId, HeapError> {
        self.chain_cell_keeping(prototype, Value::UNDEFINED)
    }

    fn chain_cell_keeping(
        &mut self,
        prototype: ObjectId,
        keep: Value,
    ) -> Result<ValidityCellId, HeapError> {
        self.ensure_prototype(prototype);
        if let Some(cell) = self.prototypes.get(&prototype).and_then(|info| info.cell) {
            return Ok(cell);
        }
        let need = Need {
            cells: 1,
            ..Need::default()
        };
        self.safepoint(&need, &[Value::object(prototype), keep])?;
        self.register_chain(prototype, &need)?;
        let cell = ValidityCellId(
            self.cells
                .alloc(ValidityCell { valid: true }, &mut self.gc.room),
        );
        self.prototypes.get_mut(&prototype).unwrap().cell = Some(cell);
        Ok(cell)
    }

    #[inline]
    pub fn cell_is_valid(&self, cell: ValidityCellId) -> bool {
        self.cells.get(cell.0).valid
    }
}
