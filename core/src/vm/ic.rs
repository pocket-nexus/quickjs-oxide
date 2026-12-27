//! Inline caches: one 16-byte entry per cache site, in a store beside the code
//! store.
//!
//! The loop borrows the running unit's code across every heap call, so a
//! cache cannot live in a [`CodeUnit`]. Entries live here instead, indexed by
//! the unit's `ic_base` plus the site operand of the instruction. The store
//! sits inside the [`Heap`], as the register file does, so the collector
//! prunes it at every collection without a parameter: shape, object, cell and
//! atom indices are recycled, and an entry naming a dead record would hit on
//! a recycled id. Entries are weak.
//!
//! A unit's entries are one range. An image may defer the entire range to
//! first entry. A freed dynamic unit returns its range,
//! emptied, to a free list sorted by position, where it merges with its
//! neighbours; a unit published later takes the first range that fits.
//!
//! [`CodeUnit`]: crate::bytecode::CodeUnit
//! [`Heap`]: crate::heap::Heap

use alloc::vec::Vec;

use crate::bytecode::{CodeUnit, CodeUnitId, Opcode};
use crate::heap::arena::Arena;
use crate::heap::growth::Growth;
use crate::heap::hash::FxHashMap;
use crate::heap::object::{NONE, ObjectHeader, ObjectKind, flags};
use crate::heap::string::StringRecord;
use crate::heap::values::ValueHeap;
use crate::heap::{Heap, HeapError};
use crate::shape::{STATIC_CELL, ValidityCell};
use crate::value::{ShapeId, ValidityCellId, Value};

/// What a cache site caches; decides how [`IcStore::prune`] reads an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum IcKind {
    /// `GetField`: `shape`, `holder`, `slot`, `cell`.
    Get,
    /// `SetField`: `shape_before`, `shape_after`, `slot`, `cell`.
    Set,
    /// `GetGlobal`, `GetGlobalOrUndefined`, `SetGlobal`: `generation`, `slot`,
    /// `flags`.
    Global,
    /// `New`: `target_shape`, packed `(proto_slot, slots, state, samples,
    /// resets, ctor_width, is_super)`, `target_obj`, `end_shape` (or `NONE`).
    Construct,
    /// `NewObjectLit`: the final shape, cached weakly in `w0`.
    Literal,
}

impl IcKind {
    /// The kind of cache an opcode's site indexes, if it has one.
    pub const fn of(op: Opcode) -> Option<IcKind> {
        match op {
            Opcode::GetField => Some(IcKind::Get),
            Opcode::SetField => Some(IcKind::Set),
            Opcode::GetGlobal | Opcode::GetGlobalOrUndefined | Opcode::SetGlobal => {
                Some(IcKind::Global)
            }
            Opcode::New => Some(IcKind::Construct),
            Opcode::NewObjectLit => Some(IcKind::Literal),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            IcKind::Get => "get",
            IcKind::Set => "set",
            IcKind::Global => "global",
            IcKind::Construct => "construct",
            IcKind::Literal => "literal",
        }
    }
}

/// The `c` operand of a `GetField` or `SetField` that has no cache: a unit
/// with more than 255 named-property sites caches the first 255 and gives
/// the rest this site, whose entry is reserved and never filled.
pub const FIELD_NO_SITE: u8 = u8::MAX;

/// The site of a global form past the first 65,535 of a unit: reserved and
/// never filled, as [`FIELD_NO_SITE`].
pub const GLOBAL_NO_SITE: u32 = u16::MAX as u32;

/// A resolved cache-store index paired with the executing instruction's `pc`
/// when inline-cache statistics are enabled. In release builds without
/// `ic-stats`, this is a single `usize`.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(any(feature = "ic-stats", debug_assertions)), repr(transparent))]
pub(crate) struct IcSite {
    pub index: usize,
    #[cfg(any(feature = "ic-stats", debug_assertions))]
    pc: u32,
}

impl IcSite {
    #[inline(always)]
    pub(crate) const fn at(index: usize, pc: u32) -> Self {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        {
            Self { index, pc }
        }
        #[cfg(not(any(feature = "ic-stats", debug_assertions)))]
        {
            let _ = pc;
            Self { index }
        }
    }

    /// Constructs a site inside the dispatch loop, where `next_pc` has already
    /// advanced past the executing instruction.
    #[inline(always)]
    pub(crate) const fn before(index: usize, next_pc: usize) -> Self {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        {
            Self {
                index,
                pc: (next_pc - 1) as u32,
            }
        }
        #[cfg(not(any(feature = "ic-stats", debug_assertions)))]
        {
            let _ = next_pc;
            Self { index }
        }
    }

    #[cfg(any(feature = "ic-stats", debug_assertions))]
    #[inline(always)]
    pub(crate) const fn pc(self) -> u32 {
        self.pc
    }
}

#[cfg(not(any(feature = "ic-stats", debug_assertions)))]
const _: () = assert!(size_of::<IcSite>() == size_of::<usize>());

/// One cache entry, read by the inline hit paths. The meaning of the words
/// depends on the site's [`IcKind`].
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IcEntry {
    pub w0: u32,
    pub w1: u32,
    pub w2: u32,
    pub w3: u32,
}

const _: () = assert!(size_of::<IcEntry>() == 16);

/// Bytes one cache site holds: its entry and its kind.
pub const ENTRY_BYTES: usize = size_of::<IcEntry>() + size_of::<IcKind>();

/// `w0` of an empty entry: no shape has this index.
pub const EMPTY_TAG: u32 = NONE;
/// `w0` of a `GetField` entry filled for a string receiver: the property was
/// found on `%String.prototype%` or above it.
pub const STRING_RECEIVER_TAG: u32 = NONE - 1;
/// `w0` of a megamorphic site: it saw more than [`POLY`] receiver shapes and
/// records nothing more.
pub const MEGA_TAG: u32 = NONE - 3;
/// `w0` of a `GetField` entry for `length` read on an array or a string: the
/// array's length or the string's unit count, with no shape to compare.
pub const LENGTH_TAG: u32 = NONE - 4;
/// Entries a polymorphic site probes, in order, on the out-of-line path.
pub const POLY: usize = 4;
/// Maximum entries of the direct-mapped table megamorphic `GetField` sites
/// share. The default policy reserves this many entries on the first fill.
pub const MEGA_ENTRIES: usize = 4096;
const COMPACT_MEGA_ENTRIES: usize = 256;
/// Allow isolated collisions without permanently doubling the table.
const MEGA_COLLISIONS: u8 = 64;
const EMPTY_MEGA: (u32, u32, IcEntry) = (EMPTY_TAG, NONE, IcEntry::EMPTY);

/// The full-size bucket. Smaller tables use a prefix of its bits.
#[inline]
fn mega_bucket(shape: u32, key: u32) -> usize {
    let hash = shape.wrapping_mul(0x9E37_79B9) ^ key.wrapping_mul(0x85EB_CA6B);
    (hash >> (u32::BITS - MEGA_ENTRIES.ilog2())) as usize
}

/// Construct-site learning states packed into `IcEntry::w1` bits 16..18.
pub const CONSTRUCT_WARMUP: u32 = 0;
pub const CONSTRUCT_STEADY: u32 = 1;
pub const CONSTRUCT_UNSTABLE: u32 = 2;
/// Consecutive identical constructor-end shapes required before shrinking
/// below `MIN_OPEN_SLOTS` or committing post-constructor slot counts.
pub(crate) const CONSTRUCT_WARMUP_SAMPLES: u32 = 8;
/// Maximum constructor/prototype resets before locking a site to safe fallback.
pub(crate) const CONSTRUCT_MAX_RESETS: u32 = 3;

impl IcEntry {
    pub const EMPTY: IcEntry = IcEntry {
        w0: EMPTY_TAG,
        w1: NONE,
        w2: NONE,
        w3: NONE,
    };

    /// Packs a `Construct` cache entry's metadata word (`w1`).
    #[inline]
    pub(crate) const fn pack_construct_meta(
        proto_slot: u32,
        slots: u32,
        state: u32,
        samples: u32,
        resets: u32,
        ctor_width: u32,
        is_super: bool,
    ) -> u32 {
        (proto_slot & 0xFF)
            | ((slots & 0xFF) << 8)
            | ((state & 0x3) << 16)
            | ((samples & 0xF) << 18)
            | ((resets & 0x3) << 22)
            | ((ctor_width & 0x7F) << 24)
            | ((is_super as u32) << 31)
    }

    #[inline]
    pub(crate) const fn construct_proto_slot(self) -> u32 {
        self.w1 & 0xFF
    }

    /// Learned receiver slot reservation of a `Construct` cache entry.
    #[inline]
    pub const fn construct_slots(self) -> u32 {
        (self.w1 >> 8) & 0xFF
    }

    /// Learning state (`CONSTRUCT_WARMUP`, `CONSTRUCT_STEADY`, or `CONSTRUCT_UNSTABLE`).
    #[inline]
    pub const fn construct_state(self) -> u32 {
        (self.w1 >> 16) & 0x3
    }

    #[inline]
    pub(crate) const fn construct_samples(self) -> u32 {
        (self.w1 >> 18) & 0xF
    }

    /// Number of resets recorded on a `Construct` cache entry.
    #[inline]
    pub const fn construct_resets(self) -> u32 {
        (self.w1 >> 22) & 0x3
    }

    #[inline]
    pub(crate) const fn construct_ctor_width(self) -> u32 {
        (self.w1 >> 24) & 0x7F
    }

    #[inline]
    pub(crate) const fn construct_is_super(self) -> bool {
        (self.w1 >> 31) != 0
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.w0 == EMPTY_TAG
    }

    /// Whether the inline entry holds a shape rather than an empty or
    /// megamorphic mark.
    #[inline]
    pub fn is_filled(&self) -> bool {
        self.w0 < LENGTH_TAG || self.w0 == STRING_RECEIVER_TAG || self.w0 == LENGTH_TAG
    }

    /// The validity cell of a filled `GetField` or `SetField` entry.
    pub fn cell(&self) -> ValidityCellId {
        ValidityCellId(self.w3)
    }
}

/// A `GetField` hit: an own hit is one shape compare and a load; a prototype or
/// string-receiver hit adds the cell test. It takes the heap's arenas rather
/// than the heap, so the loop keeps its register window borrowed across it.
#[inline(always)]
pub(crate) fn get_hit(
    objects: &Arena<ObjectHeader>,
    cells: &Arena<ValidityCell>,
    values: &ValueHeap,
    strings: &Arena<StringRecord>,
    entry: IcEntry,
    receiver: Value,
) -> Option<Value> {
    let holder = if let Some(object) = receiver.as_object() {
        let header = objects.get(object.0);
        if header.shape.0 != entry.w0 {
            if entry.w0 == LENGTH_TAG && header.kind == ObjectKind::Array {
                return Some(length_value(header.payload as usize));
            }
            return None;
        }
        if entry.w1 == NONE {
            return Some(values.get_at(header.slots_start + entry.w2));
        }
        entry.w1
    } else {
        let string = receiver.as_string()?;
        if entry.w0 == LENGTH_TAG {
            return Some(length_value(strings.get(string.index()).len()));
        }
        if entry.w0 != STRING_RECEIVER_TAG {
            return None;
        }
        entry.w1
    };
    if !cells.get(entry.w3).valid {
        return None;
    }
    Some(values.get_at(objects.get(holder).slots_start + entry.w2))
}

/// A length as a value: an `Int32` below 2^31.
#[inline(always)]
fn length_value(length: usize) -> Value {
    match i32::try_from(length) {
        Ok(length) => Value::int32(length),
        Err(_) => Value::number(length as f64),
    }
}

/// A `SetField` hit: a write to an existing own data property when the shape
/// matches (`w1 == w0`); a dictionary own writable data write when `w1 == NONE`
/// and the dictionary's validity cell holds; or a transition when `w1 != NONE`,
/// the chain's cell holds, the slot is inside the reserved range and the object
/// is extensible and not a prototype (whose shape change must invalidate).
#[inline(always)]
pub(crate) fn set_hit(
    objects: &mut Arena<ObjectHeader>,
    cells: &Arena<ValidityCell>,
    values: &mut ValueHeap,
    entry: IcEntry,
    receiver: Value,
    value: Value,
) -> bool {
    let Some(object) = receiver.as_object() else {
        return false;
    };
    let header = objects.get_mut(object.0);
    if header.shape.0 != entry.w0 {
        return false;
    }
    if entry.w1 == entry.w0 {
        values.set_at(header.slots_start + entry.w2, value);
        return true;
    }
    if entry.w1 == NONE {
        if !cells.get(entry.w3).valid {
            return false;
        }
        values.set_at(header.slots_start + entry.w2, value);
        return true;
    }
    let plain = header.flags & (flags::EXTENSIBLE | flags::USED_AS_PROTOTYPE);
    if entry.w2 >= header.slots().len || plain != flags::EXTENSIBLE || !cells.get(entry.w3).valid {
        return false;
    }
    header.shape = ShapeId(entry.w1);
    values.set_at(header.slots_start + entry.w2, value);
    true
}

/// Hit and miss counters per cache kind, kept with the `ic-stats` feature and
/// in debug builds (so tests can see hits): release builds without the feature
/// carry no counter.
#[derive(Clone, Debug, Default)]
pub struct IcStats {
    /// Inline entry hits, including a polymorphic site's latest shape.
    pub mono_hits: [u64; 5],
    /// Hits on the out-of-line probe of a polymorphic row.
    pub poly_hits: [u64; 5],
    /// Misses that filled or refilled an entry.
    pub fills: [u64; 5],
    /// Misses that did not: an accessor, a dictionary, a complete miss, a
    /// megamorphic site.
    pub unfilled: [u64; 5],
    /// Misses per executed instruction, keyed by unit and instruction index so
    /// instructions sharing a reserved no-cache site are counted separately.
    pub site_misses: FxHashMap<CodeUnitId, FxHashMap<u32, u64>>,
    /// `IterStart`s that walked a pristine array by index, and the ones that
    /// ran the protocol.
    pub iter_pristine: u64,
    pub iter_generic: u64,
}

impl IcStats {
    /// Misses recorded for instruction `pc` of `unit`.
    pub fn misses_at(&self, unit: CodeUnitId, pc: u32) -> u64 {
        self.site_misses
            .get(&unit)
            .and_then(|unit_misses| unit_misses.get(&pc))
            .copied()
            .unwrap_or(0)
    }
}

/// Every cache entry of every published unit: unit `u`'s entries are
/// `entries[base..base + u.ic_count]` once `u.ic_base() == Some(base)`.
#[derive(Default)]
pub struct IcStore {
    pub(crate) entries: Vec<IcEntry>,
    pub(crate) kinds: Vec<IcKind>,
    /// The ranges no unit holds, as `(start, len)`, sorted and never
    /// adjacent; their entries are empty.
    free: Vec<(u32, u32)>,
    /// Ranges that can still be returned by a collection.
    returnable: usize,
    /// The rows of polymorphic sites, each owned by one site.
    pub(crate) poly: Vec<[IcEntry; POLY]>,
    /// Row indices by site, or NONE. Allocated only up to sites that turn
    /// polymorphic; the inline entry keeps the latest successful shape.
    poly_sites: Vec<u32>,
    /// The kind of each row's site.
    poly_kinds: Vec<IcKind>,
    /// Rows no site owns, reused first.
    poly_free: Vec<u32>,
    /// The megamorphic table: `(shape, key)` and a `GetField` entry for that
    /// shape; empty until a site goes megamorphic.
    mega: Vec<(u32, u32, IcEntry)>,
    /// Conflicts that a larger table could resolve since the last growth
    /// attempt or collection.
    mega_collisions: u8,
    #[cfg(any(feature = "ic-stats", debug_assertions))]
    stats: IcStats,
}

impl Heap {
    /// Preflight an image's cache storage, either in bulk at load time or
    /// one unit at a time on entry. A collection can only make an earlier
    /// placement possible. Reserve before publishing any range.
    pub(crate) fn prepare_image_caches(
        &mut self,
        end: usize,
        keep: &[Value],
    ) -> Result<(), HeapError> {
        use crate::heap::Need;
        u32::try_from(end).map_err(|_| HeapError::OutOfMemory)?;
        let entries = end.saturating_sub(self.ics.entries.capacity());
        let kinds = end.saturating_sub(self.ics.kinds.capacity());
        let extra = entries
            .checked_mul(size_of::<IcEntry>())
            .and_then(|n| n.checked_add(kinds * size_of::<IcKind>()))
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(HeapError::OutOfMemory)?;
        self.safepoint(
            &Need {
                extra,
                ..Need::default()
            },
            keep,
        )?;
        let additional = end.saturating_sub(self.ics.len());
        self.ics
            .entries
            .try_reserve_exact(additional)
            .map_err(|_| HeapError::OutOfMemory)?;
        self.ics
            .kinds
            .try_reserve_exact(additional)
            .map_err(|_| HeapError::OutOfMemory)?;
        Ok(())
    }

    pub(crate) fn activate_image_caches(
        &mut self,
        unit: &CodeUnit,
        keep: &[Value],
    ) -> Result<(), HeapError> {
        debug_assert!(unit.ic_base().is_none() && unit.ic_count > 0);
        let end = |store: &IcStore| {
            let (start, _) = store.placement(unit.ic_count);
            start
                .checked_add(unit.ic_count)
                .ok_or(HeapError::OutOfMemory)
        };
        let needed = end(&self.ics)? as usize;
        let capacity = self.ics.entries.capacity().min(self.ics.kinds.capacity());
        if needed <= capacity {
            self.ics.reserve(unit, false);
            return Ok(());
        }
        // Avoid copying both arrays on every first call to a small
        // function. Allow spare capacity only if it already fits the cap.
        const SITE: usize = size_of::<IcEntry>() + size_of::<IcKind>();
        let step = crate::heap::arena::compact_step(capacity, SITE);
        let target = if capacity > 0 && step * SITE <= self.remaining_bytes() {
            needed.max(capacity + step)
        } else {
            needed
        };
        if self.prepare_image_caches(target, keep).is_err() {
            // Drop optional slack and re-plan after a possible collection
            // of a dynamic unit. Retry only if the requirement fell.
            let next = end(&self.ics)? as usize;
            if next >= target {
                return Err(HeapError::OutOfMemory);
            }
            self.prepare_image_caches(next, keep)?;
        }
        self.ics.reserve(unit, false);
        Ok(())
    }

    /// Records a cache miss for the currently executing frame's instruction.
    #[inline(always)]
    pub(crate) fn count_ic_miss(&mut self, site: IcSite, kind: IcKind, filled: bool) {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        {
            let unit = self.vm.frames.last().expect("a frame").unit;
            self.ics.count_miss(unit, site.pc(), kind, filled);
        }
        let _ = (site, kind, filled);
    }

    /// Fills are optional and cannot collect: their guards are weak.
    /// Keep the existing entry if a new row would exceed the cap.
    pub(crate) fn record_field(&mut self, index: usize, fill: IcEntry) -> bool {
        let current = self.ics.entry(index);
        if current.is_filled()
            && current.w0 != fill.w0
            && self.ics.poly_row(index).is_none()
            && !self.ics.prepare_row(index, self.remaining_bytes())
        {
            return false;
        }
        self.ics.record(index, fill)
    }

    /// Admit code and all cache storage before publishing either. Re-plan
    /// after collection because a dead unit may have returned its range.
    pub(crate) fn admit_code(
        &mut self,
        unit: &mut CodeUnit,
        dynamic: bool,
    ) -> Result<(), HeapError> {
        let bytes = if dynamic { unit.bytes() } else { 0 };
        let prepare = |heap: &mut Heap| -> Result<(), HeapError> {
            let room = heap
                .remaining_bytes()
                .checked_sub(bytes)
                .ok_or(HeapError::OutOfMemory)?;
            let room = if dynamic {
                room.checked_sub(heap.code.growth(&heap.gc.room)?)
                    .ok_or(HeapError::OutOfMemory)?
            } else {
                room
            };
            heap.ics.prepare_sites(unit.ic_count, dynamic, room)?;
            if dynamic {
                heap.code.reserve_pin()?;
            }
            Ok(())
        };
        if prepare(self).is_err() {
            let mark = self.roots().mark();
            for atom in unit.key_atom_uses() {
                self.roots().push(Value::string(atom));
            }
            self.collect();
            self.roots().truncate(mark);
            prepare(self)?;
        }
        self.ics.reserve(unit, dynamic);
        Ok(())
    }

    pub(crate) fn record_mega(&mut self, key: u32, fill: IcEntry) -> bool {
        let bucket = mega_bucket(fill.w0, key);
        let len = self.ics.mega.len();
        if len == 0 {
            let initial = if self.gc.room.compact_growth {
                COMPACT_MEGA_ENTRIES
            } else {
                MEGA_ENTRIES
            };
            if !self.grow_mega(initial) {
                return false;
            }
        } else if len < MEGA_ENTRIES && self.ics.mega_needs_growth(bucket) {
            // If optional growth fails, replace the old bucket as usual.
            self.grow_mega(len * 2);
        }
        let index = self.ics.mega_index(bucket);
        self.ics.mega[index] = (fill.w0, key, fill);
        true
    }

    /// A fill holds weak guards, so it cannot collect. Reserve only the
    /// additional space and split each old bucket in place.
    fn grow_mega(&mut self, target: usize) -> bool {
        let old = self.ics.mega.len();
        debug_assert!(old == 0 || target == old * 2);
        let growth = Growth::for_len(&self.ics.mega, target);
        if growth.bytes > self.remaining_bytes() || growth.reserve(&mut self.ics.mega).is_err() {
            return false;
        }
        self.ics.mega.resize(target, EMPTY_MEGA);
        // One more hash bit maps i to 2i or 2i + 1. Moving backwards
        // keeps every unread entry intact, including bucket zero.
        for i in (0..old).rev() {
            let (shape, key, entry) = core::mem::replace(&mut self.ics.mega[i], EMPTY_MEGA);
            if entry.is_filled() {
                let next = self.ics.mega_index(mega_bucket(shape, key));
                debug_assert_eq!(next / 2, i);
                self.ics.mega[next] = (shape, key, entry);
            }
        }
        true
    }
}

impl IcStore {
    /// Reserve the row's return path too, so a collection or a transition
    /// to megamorphic never has to grow the free list.
    fn prepare_row(&mut self, index: usize, room: usize) -> bool {
        let rows = self.poly.len() + usize::from(self.poly_free.is_empty());
        let poly = Growth::for_len(&self.poly, rows);
        let kinds = Growth::for_len(&self.poly_kinds, rows);
        let free = Growth::for_len(&self.poly_free, rows);
        let sites = Growth::for_len(&self.poly_sites, index + 1);
        poly.bytes + kinds.bytes + free.bytes + sites.bytes <= room
            && poly.reserve(&mut self.poly).is_ok()
            && kinds.reserve(&mut self.poly_kinds).is_ok()
            && free.reserve(&mut self.poly_free).is_ok()
            && sites.reserve(&mut self.poly_sites).is_ok()
    }

    /// First fit, extending the last free range if it reaches the end.
    fn placement(&self, count: u32) -> (u32, Option<usize>) {
        let end = self.entries.len() as u32;
        if count != 0 {
            if let Some(pos) = self.free.iter().position(|&(_, len)| len >= count) {
                return (self.free[pos].0, Some(pos));
            }
            if let Some(&(start, len)) = self.free.last()
                && start + len == end
            {
                return (start, Some(self.free.len() - 1));
            }
        }
        (end, None)
    }

    fn prepare_sites(&mut self, count: u32, dynamic: bool, room: usize) -> Result<(), HeapError> {
        if count == 0 {
            return Ok(());
        }
        let (first, pos) = self.placement(count);
        let len = first.checked_add(count).ok_or(HeapError::OutOfMemory)? as usize;
        let entries = Growth::for_len(&self.entries, len);
        let kinds = Growth::for_len(&self.kinds, len);
        // Each outstanding dynamic range can create at most one new hole.
        let consumed = pos.is_some_and(|p| self.free[p].1 <= count);
        let holes =
            self.free.len() - usize::from(consumed) + self.returnable + usize::from(dynamic);
        let free = Growth::for_len(&self.free, holes);
        let bytes = entries
            .bytes
            .saturating_add(kinds.bytes)
            .saturating_add(free.bytes);
        if bytes > room {
            return Err(HeapError::OutOfMemory);
        }
        entries.reserve(&mut self.entries)?;
        kinds.reserve(&mut self.kinds)?;
        free.reserve(&mut self.free)
    }

    /// Commit the range after preparing the unit or the entire image.
    pub(crate) fn reserve(&mut self, unit: &CodeUnit, dynamic: bool) {
        let count = unit.ic_count;
        if count == 0 {
            unit.ic_base.set(0);
            return;
        }
        let (first, pos) = self.placement(count);
        if let Some(pos) = pos {
            let len = self.free[pos].1;
            if len <= count {
                self.free.remove(pos);
            } else {
                self.free[pos] = (first + count, len - count);
            }
        }
        self.returnable += usize::from(dynamic);
        let len = (first + count) as usize;
        if len > self.entries.len() {
            self.entries.resize(len, IcEntry::EMPTY);
            self.kinds.resize(len, IcKind::Get);
        }
        // Sites the instructions do not name (the reserved no-cache field
        // site) keep the field kind and stay empty.
        let first = first as usize;
        self.kinds[first..len].fill(IcKind::Get);
        for insn in unit.code.iter() {
            if let (Some(kind), Some(site)) = (IcKind::of(insn.op), insn.site()) {
                self.kinds[first + site as usize] = kind;
            }
        }
        unit.ic_base.set(first as u32);
    }

    /// Empties the entries of a freed unit and returns its range (and the
    /// polymorphic rows its sites own) to the free lists.
    pub(crate) fn release(&mut self, id: CodeUnitId, unit: &CodeUnit) {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        self.stats.site_misses.remove(&id);
        #[cfg(not(any(feature = "ic-stats", debug_assertions)))]
        let _ = id;
        let (start, count) = (unit.ic_base.get(), unit.ic_count);
        if count == 0 {
            return;
        }
        self.returnable -= 1;
        let range = start as usize..(start + count) as usize;
        for index in range.clone() {
            if let Some(row) = self.poly_sites.get_mut(index)
                && *row != NONE
            {
                self.poly[*row as usize] = [IcEntry::EMPTY; POLY];
                self.poly_free.push(*row);
                *row = NONE;
            }
            self.entries[index] = IcEntry::EMPTY;
        }
        let position = self.free.partition_point(|&(free, _)| free < start);
        let after = self
            .free
            .get(position)
            .is_some_and(|&(free, _)| free == start + count);
        let before = position > 0 && {
            let (free, len) = self.free[position - 1];
            free + len == start
        };
        match (before, after) {
            (true, true) => {
                let (_, next) = self.free.remove(position);
                self.free[position - 1].1 += count + next;
            }
            (true, false) => self.free[position - 1].1 += count,
            (false, true) => {
                let next = &mut self.free[position];
                *next = (start, next.1 + count);
            }
            (false, false) => self.free.insert(position, (start, count)),
        }
    }

    /// Entries no unit holds.
    pub fn free_len(&self) -> usize {
        self.free.iter().map(|&(_, len)| len as usize).sum()
    }

    /// Debug check: every free entry is empty and no free row is linked.
    pub(crate) fn verify_free(&self) {
        for &(start, len) in &self.free {
            let range = start as usize..(start + len) as usize;
            assert!(
                self.entries[range.clone()].iter().all(IcEntry::is_empty),
                "gc verify: a free cache range at {start} is not empty"
            );
            assert!(
                range
                    .into_iter()
                    .all(|index| { self.poly_sites.get(index).copied().unwrap_or(NONE) == NONE }),
                "gc verify: a free cache range at {start} keeps a row"
            );
        }
        assert!(self.free.len() + self.returnable <= self.free.capacity());
        for &row in &self.poly_free {
            assert!(
                self.poly[row as usize].iter().all(IcEntry::is_empty),
                "gc verify: free polymorphic row {row} is not empty"
            );
        }
    }

    #[inline(always)]
    pub fn entry(&self, index: usize) -> IcEntry {
        self.entries[index]
    }

    pub fn kind(&self, index: usize) -> IcKind {
        self.kinds[index]
    }

    /// The row of a polymorphic site.
    #[inline]
    pub fn poly_row(&self, index: usize) -> Option<&[IcEntry; POLY]> {
        let row = self.poly_sites.get(index).copied().unwrap_or(NONE);
        (row != NONE).then(|| &self.poly[row as usize])
    }

    /// A row hit becomes the inline entry, without changing its guards or
    /// the weak references retained by the row.
    #[inline]
    pub(crate) fn promote(&mut self, index: usize, entry: IcEntry) {
        self.entries[index] = entry;
    }

    /// Records a fill of site `index`. A shape-keyed site (`GetField`,
    /// `SetField`) is monomorphic until a second key arrives, then
    /// polymorphic up to [`POLY`] keys, then megamorphic; a refill for a key
    /// it holds replaces that entry. The other kinds hold one entry. Returns
    /// whether the entry was stored.
    pub(crate) fn record(&mut self, index: usize, fill: IcEntry) -> bool {
        let kind = self.kinds[index];
        let current = self.entries[index];
        if current.w0 == MEGA_TAG {
            return false;
        }
        let row_index = self.poly_sites.get(index).copied().unwrap_or(NONE);
        if !matches!(kind, IcKind::Get | IcKind::Set) || (row_index == NONE && !current.is_filled())
        {
            self.entries[index] = fill;
            return true;
        }
        if row_index == NONE {
            if current.w0 == fill.w0 {
                self.entries[index] = fill;
            } else {
                let entries = [current, fill, IcEntry::EMPTY, IcEntry::EMPTY];
                let row = match self.poly_free.pop() {
                    Some(row) => {
                        self.poly[row as usize] = entries;
                        self.poly_kinds[row as usize] = kind;
                        row
                    }
                    None => {
                        self.poly.push(entries);
                        self.poly_kinds.push(kind);
                        self.poly.len() as u32 - 1
                    }
                };
                if self.poly_sites.len() <= index {
                    self.poly_sites.resize(index + 1, NONE);
                }
                self.poly_sites[index] = row;
                self.entries[index] = fill;
            }
            return true;
        }
        let row = &mut self.poly[row_index as usize];
        let slot = row
            .iter()
            .position(|entry| entry.w0 == fill.w0)
            .or_else(|| row.iter().position(IcEntry::is_empty));
        match slot {
            Some(slot) => {
                row[slot] = fill;
                self.entries[index] = fill;
                true
            }
            None => {
                let row = row_index;
                self.poly[row as usize] = [IcEntry::EMPTY; POLY];
                self.poly_free.push(row);
                self.poly_sites[index] = NONE;
                self.entries[index] = IcEntry {
                    w0: MEGA_TAG,
                    ..IcEntry::EMPTY
                };
                false
            }
        }
    }

    /// Scale the full-size bucket to the current power-of-two length.
    /// An empty table gives index zero, which `get` treats as a miss.
    #[inline]
    fn mega_index(&self, bucket: usize) -> usize {
        bucket * self.mega.len() / MEGA_ENTRIES
    }

    fn mega_needs_growth(&mut self, bucket: usize) -> bool {
        let (shape, key, entry) = self.mega[self.mega_index(bucket)];
        if !entry.is_filled() || mega_bucket(shape, key) == bucket {
            return false;
        }
        self.mega_collisions += 1;
        if self.mega_collisions < MEGA_COLLISIONS {
            return false;
        }
        self.mega_collisions = 0;
        true
    }

    /// The megamorphic table's entry for a receiver shape and a key.
    #[inline]
    pub(crate) fn mega_entry(&self, shape: u32, key: u32) -> Option<IcEntry> {
        let index = self.mega_index(mega_bucket(shape, key));
        let &(entry_shape, entry_key, entry) = self.mega.get(index)?;
        (entry_shape == shape && entry_key == key).then_some(entry)
    }

    /// Whether site `index` is megamorphic.
    #[inline]
    pub(crate) fn is_megamorphic(&self, index: usize) -> bool {
        self.entries[index].w0 == MEGA_TAG
    }

    /// Empties every entry of `kind` (the global generation wrapped).
    pub(crate) fn clear_kind(&mut self, kind: IcKind) {
        for (entry, &entry_kind) in self.entries.iter_mut().zip(&self.kinds) {
            if entry_kind == kind {
                *entry = IcEntry::EMPTY;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Bytes the entries, their kinds, the free lists and the polymorphic
    /// and megamorphic tables reserve.
    pub fn bytes(&self) -> usize {
        self.entries.capacity() * size_of::<IcEntry>()
            + self.kinds.capacity() * size_of::<IcKind>()
            + self.free.capacity() * size_of::<(u32, u32)>()
            + self.poly.capacity() * size_of::<[IcEntry; POLY]>()
            + self.poly_sites.capacity() * size_of::<u32>()
            + self.poly_kinds.capacity() * size_of::<IcKind>()
            + self.poly_free.capacity() * size_of::<u32>()
            + self.mega.capacity() * size_of::<(u32, u32, IcEntry)>()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Monomorphic entries that are filled.
    pub fn filled(&self) -> usize {
        self.entries
            .iter()
            .enumerate()
            .filter(|(index, entry)| {
                entry.is_filled() && self.poly_sites.get(*index).copied().unwrap_or(NONE) == NONE
            })
            .count()
    }

    /// Sites by state: monomorphic, polymorphic, megamorphic.
    pub fn site_states(&self) -> (usize, usize, usize) {
        let count = |tag: u32| self.entries.iter().filter(|entry| entry.w0 == tag).count();
        let poly = self.poly_sites.iter().filter(|&&row| row != NONE).count();
        (self.filled(), poly, count(MEGA_TAG))
    }

    // ---- ic-stats ----

    #[inline(always)]
    pub(crate) fn count_hit(&mut self, kind: IcKind) {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        {
            self.stats.mono_hits[kind as usize] += 1;
        }
        let _ = kind;
    }

    #[inline(always)]
    pub(crate) fn count_iteration(&mut self, pristine: bool) {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        {
            if pristine {
                self.stats.iter_pristine += 1;
            } else {
                self.stats.iter_generic += 1;
            }
        }
        let _ = pristine;
    }

    #[inline(always)]
    pub(crate) fn count_poly_hit(&mut self, kind: IcKind) {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        {
            self.stats.poly_hits[kind as usize] += 1;
        }
        let _ = kind;
    }

    #[cfg(any(feature = "ic-stats", debug_assertions))]
    #[inline(always)]
    pub(crate) fn count_miss(&mut self, unit: CodeUnitId, pc: u32, kind: IcKind, filled: bool) {
        let k = kind as usize;
        if filled {
            self.stats.fills[k] += 1;
        } else {
            self.stats.unfilled[k] += 1;
        }
        *self
            .stats
            .site_misses
            .entry(unit)
            .or_default()
            .entry(pc)
            .or_insert(0) += 1;
    }

    /// The counters, with the `ic-stats` feature or in a debug build.
    pub fn stats(&self) -> Option<&IcStats> {
        #[cfg(any(feature = "ic-stats", debug_assertions))]
        return Some(&self.stats);
        #[cfg(not(any(feature = "ic-stats", debug_assertions)))]
        None
    }

    // ---- collection ----

    /// Every record the filled entries name, for the stress verifier.
    pub(crate) fn named_records(&self) -> impl Iterator<Item = Record> + '_ {
        let mono = self
            .entries
            .iter()
            .zip(&self.kinds)
            .filter(|(entry, _)| entry.is_filled())
            .flat_map(|(&entry, &kind)| records(kind, entry));
        let poly = self
            .poly
            .iter()
            .zip(&self.poly_kinds)
            .flat_map(|(row, &kind)| {
                row.iter()
                    .filter(|entry| entry.is_filled())
                    .flat_map(move |&entry| records(kind, entry))
            });
        let mega = self
            .mega
            .iter()
            .filter(|(_, _, entry)| entry.is_filled())
            .flat_map(|&(_, key, entry)| records(IcKind::Get, entry).chain(key_atom(key)));
        mono.chain(poly).chain(mega)
    }

    /// Clears every entry that names a record `live` rejects: one linear pass
    /// over the entries and the polymorphic rows, run by the collector after
    /// marking, with `live` reading the mark bits.
    pub(crate) fn prune(&mut self, mut live: impl FnMut(Record) -> bool) -> usize {
        let mut cleared = 0;
        let rows = self.poly.iter_mut().zip(&self.poly_kinds);
        let poly = rows.flat_map(|(row, kind)| row.iter_mut().map(move |entry| (entry, kind)));
        for (entry, &kind) in self.entries.iter_mut().zip(&self.kinds).chain(poly) {
            if entry.is_filled() && !records(kind, *entry).all(&mut live) {
                *entry = IcEntry::EMPTY;
                cleared += 1;
            }
        }
        // A megamorphic entry is also keyed by its property key, whose atom
        // index a dead atom gives up.
        self.mega_collisions = 0;
        for row in &mut self.mega {
            let (_, key, entry) = *row;
            if entry.is_filled()
                && !records(IcKind::Get, entry)
                    .chain(key_atom(key))
                    .all(&mut live)
            {
                *row = EMPTY_MEGA;
                cleared += 1;
            }
        }
        cleared
    }
}

/// The atom a megamorphic entry's key names, if it is one.
fn key_atom(key: u32) -> Option<Record> {
    match crate::heap::atom::PropertyKey::from_raw(key).kind() {
        crate::heap::atom::KeyKind::String(id) => Some(Record::Atom(id.index())),
        _ => None,
    }
}
/// A heap record an entry names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Record {
    Shape(u32),
    Object(u32),
    Cell(u32),
    Atom(u32),
}

/// The records a filled entry of `kind` names.
fn records(kind: IcKind, entry: IcEntry) -> impl Iterator<Item = Record> {
    let mut found = [None; 3];
    match kind {
        IcKind::Get if entry.w0 == LENGTH_TAG => {}
        IcKind::Get => {
            if entry.w0 != STRING_RECEIVER_TAG {
                found[0] = Some(Record::Shape(entry.w0));
            }
            if entry.w1 != NONE {
                found[1] = Some(Record::Object(entry.w1));
            }
            if entry.w3 != NONE && entry.w3 != STATIC_CELL.index() {
                found[2] = Some(Record::Cell(entry.w3));
            }
        }
        IcKind::Set => {
            found[0] = Some(Record::Shape(entry.w0));
            if entry.w1 != NONE {
                found[1] = Some(Record::Shape(entry.w1));
            }
            if entry.w3 != NONE && entry.w3 != STATIC_CELL.index() {
                found[2] = Some(Record::Cell(entry.w3));
            }
        }
        IcKind::Global => {}
        IcKind::Construct => {
            found[0] = Some(Record::Shape(entry.w0));
            if entry.w2 != NONE {
                found[1] = Some(Record::Object(entry.w2));
            }
            if entry.w3 != NONE {
                found[2] = Some(Record::Shape(entry.w3));
            }
        }
        IcKind::Literal => found[0] = Some(Record::Shape(entry.w0)),
    }
    found.into_iter().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::CodeBuilder;
    use crate::bytecode::builder::UnitLayout;

    /// A unit with `sites` cache sites.
    fn unit(sites: u32) -> CodeUnit {
        let mut builder = CodeBuilder::new();
        builder.a(Opcode::Return, 0);
        let mut unit = builder.finish(UnitLayout {
            register_count: 1,
            ..UnitLayout::default()
        });
        unit.ic_count = sites;
        unit
    }

    fn reserve(store: &mut IcStore, sites: u32) -> CodeUnit {
        let unit = unit(sites);
        store.prepare_sites(sites, true, usize::MAX).unwrap();
        store.reserve(&unit, true);
        unit
    }

    /// Synthetic weak guards for an exact full-table bucket.
    fn mega_fill(key: u32, bucket: usize) -> IcEntry {
        let shape = (0..65_536)
            .find(|&shape| mega_bucket(shape, key) == bucket)
            .unwrap();
        IcEntry {
            w0: shape,
            w1: 7,
            w2: 3,
            w3: 42,
        }
    }

    #[test]
    fn compact_mega_splits_preserve_weak_guards_until_pruned() {
        let mut heap = Heap::default();
        heap.gc.room.compact_growth = true;
        let first = mega_fill(1, 0);
        let last = mega_fill(2, MEGA_ENTRIES - 1);
        assert!(heap.record_mega(1, first));
        assert!(heap.record_mega(2, last));
        // These collide until the final split, when both must survive.
        let a = mega_fill(3, 32);
        let b = mega_fill(3, 33);
        assert!(heap.record_mega(3, a));
        for size in [512, 1024, 2048, 4096] {
            for i in 0..MEGA_COLLISIONS {
                assert!(heap.record_mega(3, if i % 2 == 0 { b } else { a }));
            }
            assert_eq!(heap.ics.mega.len(), size);
            assert_eq!(heap.ics.mega_entry(first.w0, 1), Some(first));
            assert_eq!(heap.ics.mega_entry(last.w0, 2), Some(last));
        }
        assert_eq!(heap.ics.mega_entry(a.w0, 3), Some(a));
        assert_eq!(heap.ics.mega_entry(b.w0, 3), Some(b));
        assert_eq!(heap.ics.prune(|r| r != Record::Atom(1)), 1);
        assert_eq!(heap.ics.mega_entry(first.w0, 1), None);
        assert_eq!(heap.ics.prune(|r| r != Record::Cell(42)), 3);
        assert_eq!(heap.ics.named_records().count(), 0);
    }

    #[test]
    fn compact_mega_only_counts_resolvable_conflicts_between_collections() {
        let mut heap = Heap::default();
        heap.gc.room.compact_growth = true;
        let a = mega_fill(1, 0);
        let alias = mega_fill(2, 0);
        let b = mega_fill(1, 1);
        for _ in 0..MEGA_COLLISIONS {
            assert!(heap.record_mega(1, a));
            assert!(heap.record_mega(1, IcEntry { w3: 43, ..a }));
            assert!(heap.record_mega(2, alias));
        }
        assert_eq!(heap.ics.mega_collisions, 0);
        for _ in 0..2 {
            for i in 0..MEGA_COLLISIONS - 1 {
                assert!(heap.record_mega(1, if i % 2 == 0 { b } else { a }));
            }
            assert_eq!(heap.ics.mega.len(), COMPACT_MEGA_ENTRIES);
            heap.ics.prune(|_| true);
            assert_eq!(heap.ics.mega_collisions, 0);
        }
    }

    #[test]
    fn deferred_ranges_share_growth_but_a_tight_cap_admits_one_site() {
        let pending = |count| {
            let unit = unit(count);
            unit.ic_base.set(u32::MAX);
            unit
        };
        for capped in [false, true] {
            let mut heap = Heap::default();
            let first = pending(64);
            heap.activate_image_caches(&first, &[]).unwrap();
            let before = heap.bytes();
            let site = size_of::<IcEntry>() + size_of::<IcKind>();
            if capped {
                heap.gc_mut().limits.max_bytes = before + site;
            }
            let second = pending(1);
            heap.activate_image_caches(&second, &[]).unwrap();
            assert_eq!(second.ic_base(), Some(64));
            let third = pending(1);
            if capped {
                assert_eq!(heap.bytes(), before + site);
                assert_eq!(
                    heap.activate_image_caches(&third, &[]),
                    Err(HeapError::OutOfMemory)
                );
                assert_eq!(third.ic_base(), None);
                assert_eq!(heap.ics.len(), 65);
            } else {
                let capacity = heap.ics.bytes();
                heap.activate_image_caches(&third, &[]).unwrap();
                assert_eq!(third.ic_base(), Some(65));
                assert_eq!(heap.ics.bytes(), capacity);
            }
        }
    }

    #[test]
    fn freed_ranges_merge_and_split() {
        let mut store = IcStore::default();
        let [a, b, c, d] = [4, 6, 3, 5].map(|sites| reserve(&mut store, sites));
        assert_eq!([&a, &b, &c, &d].map(|u| u.ic_base.get()), [0, 4, 10, 13]);
        store.release(CodeUnitId(1), &b);
        store.release(CodeUnitId(0), &a);
        assert_eq!(store.free, [(0, 10)], "adjacent ranges merge");
        store.release(CodeUnitId(2), &c);
        assert_eq!(store.free, [(0, 13)]);
        assert_eq!(store.free_len(), 13);
        // First fit, and the rest stays free.
        let e = reserve(&mut store, 8);
        assert_eq!(e.ic_base.get(), 0);
        assert_eq!(store.free, [(8, 5)]);
        // Too large for the hole: appended.
        let f = reserve(&mut store, 9);
        assert_eq!(f.ic_base.get(), 18);
        // A free range at the end grows into the new entries.
        store.release(CodeUnitId(5), &f);
        let g = reserve(&mut store, 12);
        assert_eq!(g.ic_base.get(), 18);
        assert_eq!(store.len(), 30);
        store.verify_free();
    }

    #[test]
    fn a_freed_unit_empties_its_entries_and_rows() {
        let mut store = IcStore::default();
        let a = reserve(&mut store, 2);
        store.kinds[0] = IcKind::Get;
        let fill = |shape: u32| IcEntry {
            w0: shape,
            w1: NONE,
            w2: 0,
            w3: STATIC_CELL.index(),
        };
        assert!(store.record(0, fill(1)));
        assert!(store.record(0, fill(2)));
        assert!(store.poly_row(0).is_some());
        assert!(store.record(1, fill(3)));
        store.release(CodeUnitId(0), &a);
        assert!(store.entries[..2].iter().all(IcEntry::is_empty));
        store.verify_free();
        // The next polymorphic site takes the freed row.
        let b = reserve(&mut store, 1);
        assert_eq!(b.ic_base.get(), 0);
        assert!(store.record(0, fill(4)));
        assert!(store.record(0, fill(5)));
        assert_eq!(store.poly_sites[0], 0, "the row is reused");
        assert_eq!(store.poly.len(), 1);
    }

    #[cfg(any(feature = "ic-stats", debug_assertions))]
    #[test]
    fn freed_unit_clears_per_instruction_miss_stats() {
        let mut store = IcStore::default();
        let a = reserve(&mut store, 2);
        let id = CodeUnitId(7);
        store.count_miss(id, 3, IcKind::Get, false);
        store.count_miss(id, 3, IcKind::Get, false);
        store.count_miss(id, 9, IcKind::Set, true);
        let stats = store.stats().unwrap();
        assert_eq!(stats.misses_at(id, 3), 2);
        assert_eq!(stats.misses_at(id, 9), 1);
        assert_eq!(stats.misses_at(id, 4), 0);
        store.release(id, &a);
        let stats = store.stats().unwrap();
        assert_eq!(stats.misses_at(id, 3), 0);
        assert_eq!(stats.misses_at(id, 9), 0);
        // Reusing the same id starts clean.
        store.count_miss(id, 3, IcKind::Get, false);
        assert_eq!(store.stats().unwrap().misses_at(id, 3), 1);
    }

    #[test]
    fn construct_meta_packing_and_weak_pruning_cover_all_three_ids() {
        let meta = IcEntry::pack_construct_meta(7, 128, CONSTRUCT_STEADY, 8, 3, 9, true);
        let entry = IcEntry {
            w0: 11,
            w1: meta,
            w2: 22,
            w3: 33,
        };
        assert_eq!(entry.construct_proto_slot(), 7);
        assert_eq!(entry.construct_slots(), 128);
        assert_eq!(entry.construct_state(), CONSTRUCT_STEADY);
        assert_eq!(entry.construct_samples(), 8);
        assert_eq!(entry.construct_resets(), 3);
        assert_eq!(entry.construct_ctor_width(), 9);
        assert!(entry.construct_is_super());

        for dead in [Record::Shape(11), Record::Object(22), Record::Shape(33)] {
            let mut store = IcStore::default();
            let _u = reserve(&mut store, 1);
            store.kinds[0] = IcKind::Construct;
            assert!(store.record(0, entry));
            assert_eq!(store.prune(|r| r != dead), 1, "failed to prune {dead:?}");
            assert!(store.entry(0).is_empty());
        }

        // An entry with w3 == NONE still prunes on dead w0 or w2.
        let no_end = IcEntry { w3: NONE, ..entry };
        for dead in [Record::Shape(11), Record::Object(22)] {
            let mut store = IcStore::default();
            let _u = reserve(&mut store, 1);
            store.kinds[0] = IcKind::Construct;
            assert!(store.record(0, no_end));
            assert_eq!(store.prune(|r| r != dead), 1, "failed to prune {dead:?}");
            assert!(store.entry(0).is_empty());
        }
    }
}
