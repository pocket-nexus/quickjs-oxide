//! ROM-resident initial JavaScript Realm: Flash-backed read-only heap tables
//! and the build-time Rust source emitter.
//!
//! All indices in `oxide-core` (`ObjectId`, `ShapeId`, `StringId`, `SymbolId`,
//! `Value` payloads, value-heap offsets) are 32-bit integers rather than
//! pointers, so an initial Realm built on the host at build time compiles into
//! pure `.rodata` (`static` arrays with zero runtime relocations) for any
//! target, including 32-bit `#![no_std]` microcontrollers such as ESP32.
//!
//! With the `rom-realm` feature enabled, [`Runtime::from_rom`](crate::Runtime::from_rom)
//! boots directly from a `&'static RomRealm` in O(1) time with zero RAM copied
//! for unmodified builtin objects, shapes, strings, functions, atoms, or value
//! slots. Any mutation to a ROM object transparently performs Copy-on-Write
//! into the dynamic RAM heap while preserving exact JavaScript semantics and
//! object identity.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Write as _};

use crate::builtins::Native;
use crate::heap::atom::PropertyKey;
use crate::heap::object::{
    FunctionRecord, InternalData, InternalTag, NONE, ObjectHeader, ObjectKind,
};
use crate::heap::string::{StringSlice, content_hash};
use crate::heap::symbol::SymbolRecord;
use crate::heap::values::Range;
use crate::runtime::{Intrinsic, Names, Runtime, WellKnown};
use crate::shape::{DictEntry, PropertyFlags, STATIC_CELL, TABLE_THRESHOLD, ValidityCell};
use crate::value::{ObjectId, ShapeId, StringId, SymbolId, Value};

/// Current binary/structural format version of [`RomRealm`].
pub const FORMAT_VERSION: u32 = 1;

/// One outgoing transition of a [`RomShape`], stored in
/// [`RomRealm::shape_transitions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RomTransition {
    pub key: PropertyKey,
    pub flags: PropertyFlags,
    pub child: ShapeId,
}

/// One sorted lookup entry of a deep or dictionary [`RomShape`], stored in
/// [`RomRealm::shape_lookups`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RomLookupEntry {
    pub key: PropertyKey,
    pub slot: u32,
    pub flags: PropertyFlags,
}

/// A read-only shape stored in Flash (`.rodata`). Contains no pointers so it
/// requires zero relocations and fits in pure `.rodata`.
#[derive(Clone, Copy, Debug)]
pub struct RomShape {
    /// Transition-tree parent, or [`NONE`] for roots and dictionary shapes.
    pub parent: u32,
    /// Property key added at this transition node (unused when `count == 0`).
    pub key: PropertyKey,
    pub flags: PropertyFlags,
    pub slot: u32,
    pub count: u32,
    pub width: u32,
    /// Prototype object index, or [`NONE`].
    pub prototype: u32,
    pub kind: ObjectKind,
    pub is_dictionary: bool,
    /// Range in [`RomRealm::shape_transitions`], sorted by `(key.raw(), flags.bits())`.
    pub transitions_start: u32,
    pub transitions_len: u16,
    /// Range in [`RomRealm::shape_lookups`], sorted by `key.raw()`.
    pub lookup_start: u32,
    pub lookup_len: u16,
    /// Range in [`RomRealm::dict_entries`] in insertion order (for dictionary shapes).
    pub dict_start: u32,
    pub dict_len: u16,
    pub dict_next_slot: u32,
}

/// A read-only flat string or atom stored in Flash (`.rodata`).
#[derive(Clone, Copy, Debug)]
pub struct RomString {
    /// Offset into [`RomRealm::string_bytes`] (when `one_byte`) or
    /// [`RomRealm::string_units`].
    pub data_start: u32,
    pub data_len: u32,
    /// Precomputed `content_hash().max(1)`.
    pub hash: u32,
    /// Cached canonical array index (`0 ..= 2^32 - 2`), or [`NONE`].
    pub array_index: u32,
    pub one_byte: bool,
    pub is_atom: bool,
}

/// A read-only internal payload record stored in Flash (`.rodata`).
#[derive(Clone, Copy, Debug)]
pub struct RomInternal {
    pub tag: InternalTag,
    /// Range in [`RomRealm::internal_slots`].
    pub slots_start: u32,
    pub slots_len: u32,
}

/// Initial prototype-chain dependent list stored in Flash (`.rodata`).
#[derive(Clone, Copy, Debug)]
pub struct RomPrototype {
    pub object: ObjectId,
    /// Range in [`RomRealm::prototype_dependents`].
    pub dependents_start: u32,
    pub dependents_len: u32,
}

/// Precomputed `%RegExp.prototype%` flag accessor fast-path cache.
#[derive(Clone, Copy, Debug)]
pub struct RomRegExpFlagCache {
    pub shape: ShapeId,
    pub slots: [u32; 8],
    pub getters: [ObjectId; 8],
    pub keys: [PropertyKey; 8],
    pub exec_slot: u32,
    pub exec: ObjectId,
    pub symbol_slots: [(SymbolId, u32); 5],
}

/// A complete, self-contained, position-independent initial JavaScript Realm
/// stored in read-only Flash memory (`.rodata`).
#[derive(Clone, Copy, Debug)]
pub struct RomRealm {
    pub format_version: u32,
    pub native_count: u32,
    pub global: ObjectId,
    pub intrinsics: [ObjectId; Intrinsic::COUNT],
    pub names: [u32; Names::COUNT],
    pub symbols_well_known: [u32; WellKnown::COUNT],
    pub brand: SymbolId,
    pub regexp_flags: Option<RomRegExpFlagCache>,
    pub holes_writable: bool,
    pub objects: &'static [ObjectHeader],
    pub shapes: &'static [RomShape],
    pub shape_transitions: &'static [RomTransition],
    pub shape_lookups: &'static [RomLookupEntry],
    pub dict_entries: &'static [DictEntry],
    pub strings: &'static [RomString],
    pub string_bytes: &'static [u8],
    pub string_units: &'static [u16],
    pub symbols: &'static [SymbolRecord],
    pub cells: &'static [ValidityCell],
    pub functions: &'static [FunctionRecord],
    pub internals: &'static [RomInternal],
    pub internal_slots: &'static [Value],
    pub values: &'static [Value],
    /// Sorted by `(hash, id.index())` for binary search in Flash.
    pub atoms: &'static [(u32, StringId)],
    /// Sorted by `(prototype, kind as u8)` for binary search in Flash.
    pub shape_roots: &'static [(u32, ObjectKind, ShapeId)],
    /// Sorted by `object.index()` for binary search in Flash.
    pub prototypes: &'static [RomPrototype],
    pub prototype_dependents: &'static [ObjectId],
}

impl RomRealm {
    /// Total read-only bytes held by this ROM Realm in Flash (`.rodata`).
    pub const fn rom_bytes(&self) -> usize {
        size_of::<RomRealm>()
            + core::mem::size_of_val(self.objects)
            + core::mem::size_of_val(self.shapes)
            + core::mem::size_of_val(self.shape_transitions)
            + core::mem::size_of_val(self.shape_lookups)
            + core::mem::size_of_val(self.dict_entries)
            + core::mem::size_of_val(self.strings)
            + self.string_bytes.len()
            + core::mem::size_of_val(self.string_units)
            + core::mem::size_of_val(self.symbols)
            + core::mem::size_of_val(self.cells)
            + core::mem::size_of_val(self.functions)
            + core::mem::size_of_val(self.internals)
            + core::mem::size_of_val(self.internal_slots)
            + core::mem::size_of_val(self.values)
            + core::mem::size_of_val(self.atoms)
            + core::mem::size_of_val(self.shape_roots)
            + core::mem::size_of_val(self.prototypes)
            + core::mem::size_of_val(self.prototype_dependents)
    }

    /// Looks up a ROM prototype's initial dependents slice via binary search.
    #[cfg(feature = "rom-realm")]
    #[inline]
    pub(crate) fn prototype_dependents(&self, object: ObjectId) -> &'static [ObjectId] {
        match self
            .prototypes
            .binary_search_by_key(&object.0, |entry| entry.object.0)
        {
            Ok(pos) => {
                let entry = self.prototypes[pos];
                let start = entry.dependents_start as usize;
                &self.prototype_dependents[start..start + entry.dependents_len as usize]
            }
            Err(_) => &[],
        }
    }

    /// Looks up a ROM transition-tree root shape via binary search.
    #[cfg(feature = "rom-realm")]
    #[inline]
    pub(crate) fn root_shape(&self, prototype: u32, kind: ObjectKind) -> Option<ShapeId> {
        let target = (prototype, kind as u8);
        self.shape_roots
            .binary_search_by_key(&target, |&(proto, k, _)| (proto, k as u8))
            .ok()
            .map(|pos| self.shape_roots[pos].2)
    }
}

/// Const constructors used by generated ROM Realm Rust source files.
pub mod ctor {
    use super::*;

    #[inline]
    pub const fn obj(index: u32) -> ObjectId {
        ObjectId(index)
    }

    #[inline]
    pub const fn str_id(index: u32) -> StringId {
        StringId(index)
    }

    #[inline]
    pub const fn shape_id(index: u32) -> ShapeId {
        ShapeId(index)
    }

    #[inline]
    pub const fn sym(index: u32) -> SymbolId {
        SymbolId(index)
    }

    #[inline]
    pub const fn val(bits: u64) -> Value {
        Value::from_raw_bits(bits)
    }

    #[inline]
    pub const fn key(bits: u32) -> PropertyKey {
        PropertyKey::from_raw(bits)
    }

    #[inline]
    pub const fn flags(bits: u8) -> PropertyFlags {
        PropertyFlags::from_bits(bits)
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub const fn header(
        kind: ObjectKind,
        shape: u32,
        slots_start: u32,
        slots_log: u8,
        elements_start: u32,
        elements_log: u8,
        payload: u32,
        flags: u8,
    ) -> ObjectHeader {
        ObjectHeader {
            shape: ShapeId(shape),
            slots_start,
            elements_start,
            payload,
            slots_log,
            elements_log,
            kind,
            flags,
        }
    }
}

/// Why exporting a runtime into a ROM Realm image failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RomExportError {
    /// The runtime is not quiescent (active frames, jobs, handles, etc.).
    NotQuiescent(&'static str),
    /// The runtime contains dynamic state unsupported in a static ROM image.
    UnsupportedState(&'static str),
    /// A table exceeded the ROM representation's index bounds.
    LimitExceeded(&'static str),
}

impl fmt::Display for RomExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RomExportError::NotQuiescent(reason) => write!(f, "runtime not quiescent: {reason}"),
            RomExportError::UnsupportedState(reason) => {
                write!(f, "unsupported ROM realm state: {reason}")
            }
            RomExportError::LimitExceeded(reason) => {
                write!(f, "ROM realm limit exceeded: {reason}")
            }
        }
    }
}

impl core::error::Error for RomExportError {}

/// Exports a freshly initialized, quiescent [`Runtime`] as a deterministic Rust
/// source module defining `pub static <static_name>: oxide_core::rom::RomRealm`.
///
/// Intended to be called from a `build.rs` script so the generated `.rs` file
/// can be `include!`d into a `#![no_std]` crate and placed directly into Flash.
pub fn export_rom_rust(runtime: &mut Runtime, static_name: &str) -> Result<String, RomExportError> {
    #[cfg(feature = "rom-realm")]
    if runtime.heap.rom.is_some() {
        return Err(RomExportError::UnsupportedState(
            "cannot re-export a ROM-backed runtime",
        ));
    }
    if !runtime.heap.vm.frames.is_empty() {
        return Err(RomExportError::NotQuiescent("active VM frames"));
    }
    if !runtime.heap.jobs.is_empty() {
        return Err(RomExportError::NotQuiescent("pending jobs"));
    }
    if runtime.heap.roots.handles.live_count() != 0 {
        return Err(RomExportError::NotQuiescent("live handles"));
    }
    if !runtime.heap.roots.stack.is_empty() {
        return Err(RomExportError::NotQuiescent("non-empty root stack"));
    }
    if !runtime.heap.kept.is_empty() {
        return Err(RomExportError::NotQuiescent("kept WeakRef targets"));
    }
    if !runtime.heap.rejections.is_empty() {
        return Err(RomExportError::NotQuiescent("tracked unhandled rejections"));
    }
    if !runtime.heap.modules.is_empty() {
        return Err(RomExportError::UnsupportedState("loaded modules"));
    }
    if !runtime.code.is_empty() || !runtime.heap.code.is_empty() {
        return Err(RomExportError::UnsupportedState("published bytecode units"));
    }
    if !runtime.heap.regexps.is_empty() {
        return Err(RomExportError::UnsupportedState("compiled RegExp programs"));
    }
    if runtime.heap.bigints.live_count() != 0 {
        return Err(RomExportError::UnsupportedState("BigInt records"));
    }
    if runtime.heap.payloads.bytecode.live_count() != 0 {
        return Err(RomExportError::UnsupportedState("FunctionBytecode records"));
    }
    if !runtime.heap.holey.is_empty() {
        return Err(RomExportError::UnsupportedState("holey arrays"));
    }
    if runtime.realm.regexp_instance_shape.get().is_some() {
        return Err(RomExportError::UnsupportedState(
            "cached RegExp instance shape",
        ));
    }
    if runtime.heap.closure_shapes.iter().any(Option::is_some)
        || runtime
            .heap
            .pending_closure_shapes
            .iter()
            .any(Option::is_some)
        || runtime.heap.arguments_shapes.iter().any(Option::is_some)
    {
        return Err(RomExportError::UnsupportedState(
            "cached closure or arguments shapes",
        ));
    }
    if !runtime.heap.held_atoms.is_empty() {
        return Err(RomExportError::NotQuiescent("held compilation atoms"));
    }

    // Pre-mark the builtin prototypes as USED_AS_PROTOTYPE in ROM so that
    // instantiating arrays, regexps, promises, collections, typed arrays, etc.
    // at runtime never triggers Copy-on-Write on unmodified ROM prototypes.
    for &intrinsic in &[
        Intrinsic::ObjectPrototype,
        Intrinsic::FunctionPrototype,
        Intrinsic::ArrayPrototype,
        Intrinsic::StringPrototype,
        Intrinsic::RegExpPrototype,
        Intrinsic::NumberPrototype,
        Intrinsic::BooleanPrototype,
        Intrinsic::SymbolPrototype,
        Intrinsic::BigIntPrototype,
        Intrinsic::DatePrototype,
        Intrinsic::ErrorPrototype,
        Intrinsic::PromisePrototype,
        Intrinsic::MapPrototype,
        Intrinsic::SetPrototype,
        Intrinsic::WeakMapPrototype,
        Intrinsic::WeakSetPrototype,
        Intrinsic::WeakRefPrototype,
        Intrinsic::FinalizationRegistryPrototype,
        Intrinsic::ArrayBufferPrototype,
        Intrinsic::SharedArrayBufferPrototype,
        Intrinsic::DataViewPrototype,
        Intrinsic::TypedArrayPrototype,
        Intrinsic::Int8ArrayPrototype,
        Intrinsic::Uint8ArrayPrototype,
        Intrinsic::Uint8ClampedArrayPrototype,
        Intrinsic::Int16ArrayPrototype,
        Intrinsic::Uint16ArrayPrototype,
        Intrinsic::Int32ArrayPrototype,
        Intrinsic::Uint32ArrayPrototype,
        Intrinsic::Float16ArrayPrototype,
        Intrinsic::Float32ArrayPrototype,
        Intrinsic::Float64ArrayPrototype,
        Intrinsic::BigInt64ArrayPrototype,
        Intrinsic::BigUint64ArrayPrototype,
    ] {
        let proto = runtime.realm.intrinsic(intrinsic);
        runtime.heap.ensure_prototype(proto);
    }

    // Run a full collection to discard any transient initialization garbage.
    runtime.heap.collect();

    if runtime.heap.cells.live_count() != 1
        || !runtime.heap.cells.is_live(STATIC_CELL.0)
        || !runtime.heap.cells.get(STATIC_CELL.0).valid
    {
        return Err(RomExportError::UnsupportedState(
            "expected only STATIC_CELL in validity cell arena",
        ));
    }

    // Build dense compaction maps (old index -> dense new index) for every
    // arena so swept holes from initialization take zero space in Flash.
    fn build_map(slot_count: usize, live: impl Iterator<Item = u32>) -> (Vec<u32>, Vec<u32>) {
        let mut old_to_new = alloc::vec![NONE; slot_count];
        let mut new_to_old = Vec::new();
        for old in live {
            let new = new_to_old.len() as u32;
            old_to_new[old as usize] = new;
            new_to_old.push(old);
        }
        (old_to_new, new_to_old)
    }

    let (obj_map, obj_live) = build_map(
        runtime.heap.objects.slot_count(),
        runtime.heap.objects.live_indices(),
    );
    let (shape_map, shape_live) = build_map(
        runtime.heap.shapes.slot_count(),
        runtime.heap.shapes.live_indices(),
    );
    let (str_map, str_live) = build_map(
        runtime.heap.strings.slot_count(),
        runtime.heap.strings.live_indices(),
    );
    let (sym_map, sym_live) = build_map(
        runtime.heap.symbols.slot_count(),
        runtime.heap.symbols.live_indices(),
    );
    let (fn_map, fn_live) = build_map(
        runtime.heap.payloads.functions.slot_count(),
        runtime.heap.payloads.functions.live_indices(),
    );
    let (int_map, int_live) = build_map(
        runtime.heap.payloads.internals.slot_count(),
        runtime.heap.payloads.internals.live_indices(),
    );

    let map_obj = |id: ObjectId| ObjectId(obj_map[id.index() as usize]);
    let map_obj_raw = |raw: u32| {
        if raw == NONE {
            NONE
        } else {
            obj_map[raw as usize]
        }
    };
    let map_shape = |id: ShapeId| ShapeId(shape_map[id.index() as usize]);
    let map_str = |id: StringId| StringId(str_map[id.index() as usize]);
    let map_sym = |id: SymbolId| SymbolId(sym_map[id.index() as usize]);
    let map_key = |key: PropertyKey| match key.kind() {
        crate::heap::atom::KeyKind::Index(_) => key,
        crate::heap::atom::KeyKind::String(id) => PropertyKey::atom(map_str(id)),
        crate::heap::atom::KeyKind::Symbol(id) => PropertyKey::symbol(map_sym(id)),
    };
    let map_value = |v: Value| match v.kind() {
        crate::value::Kind::Object => Value::object(map_obj(v.as_object().unwrap())),
        crate::value::Kind::String => Value::string(map_str(v.as_string().unwrap())),
        crate::value::Kind::Symbol => Value::symbol(map_sym(v.as_symbol().unwrap())),
        _ => v,
    };

    // 1. Compact objects and the value heap into a dense ROM value array.
    let mut rom_values: Vec<Value> = Vec::new();
    let mut rom_objects: Vec<ObjectHeader> = Vec::with_capacity(obj_live.len());
    for &old_idx in &obj_live {
        let mut header = *runtime.heap.objects.get(old_idx);
        header.shape = map_shape(header.shape);
        header.payload = match header.kind {
            ObjectKind::Scope | ObjectKind::Arguments => map_obj_raw(header.payload),
            ObjectKind::Function => fn_map[header.payload as usize],
            kind if kind.has_internal() => int_map[header.payload as usize],
            _ => header.payload,
        };
        let slots = header.slots();
        if slots.len > 0 {
            let start = u32::try_from(rom_values.len())
                .map_err(|_| RomExportError::LimitExceeded("value heap"))?;
            rom_values.extend(
                runtime
                    .heap
                    .values
                    .slice(slots)
                    .iter()
                    .copied()
                    .map(&map_value),
            );
            header.set_slots(Range {
                start,
                len: slots.len,
            });
        } else {
            header.set_slots(Range::EMPTY);
        }
        let elements = header.elements();
        if elements.len > 0 {
            let start = u32::try_from(rom_values.len())
                .map_err(|_| RomExportError::LimitExceeded("value heap"))?;
            rom_values.extend(
                runtime
                    .heap
                    .values
                    .slice(elements)
                    .iter()
                    .copied()
                    .map(&map_value),
            );
            header.set_elements(Range {
                start,
                len: elements.len,
            });
        } else {
            header.set_elements(Range::EMPTY);
        }
        rom_objects.push(header);
    }

    // 2. Flatten shapes, transitions, lookups, and dictionary entries.
    // Only emit static binary-search lookup tables for shapes actually held by
    // at least one ROM object (skipping unreferenced intermediate ancestor
    // shapes, which saves ~70 KiB of Flash on ESP32; lookups on those still
    // work via the parent-chain walk).
    let mut held_shapes = alloc::vec![false; shape_live.len()];
    for h in &rom_objects {
        held_shapes[h.shape.index() as usize] = true;
    }

    let mut rom_shapes: Vec<RomShape> = Vec::with_capacity(shape_live.len());
    let mut rom_transitions: Vec<RomTransition> = Vec::new();
    let mut rom_lookups: Vec<RomLookupEntry> = Vec::new();
    let mut rom_dict_entries: Vec<DictEntry> = Vec::new();

    for (new_shape_idx, &old_idx) in shape_live.iter().enumerate() {
        let id = ShapeId(old_idx);
        let shape = runtime.heap.shape(id);
        let transitions_start = u32::try_from(rom_transitions.len())
            .map_err(|_| RomExportError::LimitExceeded("shape transitions"))?;
        let mut trans: Vec<RomTransition> = Vec::new();
        for (key, flags, child) in shape.transitions.entries() {
            trans.push(RomTransition {
                key: map_key(key),
                flags,
                child: map_shape(child),
            });
        }
        trans.sort_by_key(|t| (t.key.raw(), t.flags.bits(), t.child.index()));
        let transitions_len = u16::try_from(trans.len())
            .map_err(|_| RomExportError::LimitExceeded("per-shape transitions"))?;
        rom_transitions.extend(trans);

        let is_dictionary = shape.is_dictionary();
        let (dict_start, dict_len, dict_next_slot) = if let Some(dict) = &shape.dictionary {
            let start = u32::try_from(rom_dict_entries.len())
                .map_err(|_| RomExportError::LimitExceeded("dictionary entries"))?;
            let entries: Vec<DictEntry> = dict
                .entries()
                .map(|entry| DictEntry {
                    key: map_key(entry.key),
                    flags: entry.flags,
                    slot: entry.slot,
                })
                .collect();
            let len = u16::try_from(entries.len())
                .map_err(|_| RomExportError::LimitExceeded("per-shape dictionary entries"))?;
            rom_dict_entries.extend(entries);
            (start, len, dict.next_slot_raw())
        } else {
            (0, 0, 0)
        };

        let (lookup_start, lookup_len) =
            if held_shapes[new_shape_idx] && (is_dictionary || shape.count > TABLE_THRESHOLD) {
                let start = u32::try_from(rom_lookups.len())
                    .map_err(|_| RomExportError::LimitExceeded("shape lookups"))?;
                let mut entries: Vec<RomLookupEntry> = runtime
                    .heap
                    .shape_entries(id)
                    .into_iter()
                    .map(|(key, flags, slot)| RomLookupEntry {
                        key: map_key(key),
                        slot,
                        flags,
                    })
                    .collect();
                entries.sort_by_key(|e| e.key.raw());
                let len = u16::try_from(entries.len())
                    .map_err(|_| RomExportError::LimitExceeded("per-shape lookups"))?;
                rom_lookups.extend(entries);
                (start, len)
            } else {
                (0, 0)
            };

        rom_shapes.push(RomShape {
            parent: shape.parent.map_or(NONE, |p| shape_map[p.index() as usize]),
            key: if shape.count > 0 {
                map_key(shape.key)
            } else {
                shape.key
            },
            flags: shape.flags,
            slot: shape.slot,
            count: shape.count,
            width: shape.width,
            prototype: shape
                .prototype
                .map_or(NONE, |p| obj_map[p.index() as usize]),
            kind: shape.kind,
            is_dictionary,
            transitions_start,
            transitions_len,
            lookup_start,
            lookup_len,
            dict_start,
            dict_len,
            dict_next_slot,
        });
    }

    // 3. Flatten strings into contiguous byte/unit pools and collect sorted atoms.
    let mut rom_strings: Vec<RomString> = Vec::with_capacity(str_live.len());
    let mut string_bytes: Vec<u8> = Vec::new();
    let mut string_units: Vec<u16> = Vec::new();
    let mut rom_atoms: Vec<(u32, StringId)> = Vec::new();

    for (new_idx, &old_idx) in str_live.iter().enumerate() {
        let id = StringId(old_idx);
        let record = runtime.heap.string(id);
        let (one_byte, data_start, data_len, raw_hash) = match record.slice() {
            StringSlice::OneByte(bytes) => {
                let start = u32::try_from(string_bytes.len())
                    .map_err(|_| RomExportError::LimitExceeded("string byte pool"))?;
                let len = u32::try_from(bytes.len())
                    .map_err(|_| RomExportError::LimitExceeded("string length"))?;
                string_bytes.extend_from_slice(bytes);
                let h = content_hash(bytes.iter().map(|&b| u16::from(b)));
                (true, start, len, h)
            }
            StringSlice::TwoByte(units) => {
                let start = u32::try_from(string_units.len())
                    .map_err(|_| RomExportError::LimitExceeded("string unit pool"))?;
                let len = u32::try_from(units.len())
                    .map_err(|_| RomExportError::LimitExceeded("string length"))?;
                string_units.extend_from_slice(units);
                let h = content_hash(units.iter().copied());
                (false, start, len, h)
            }
        };
        let cached_hash = raw_hash.max(1);
        if record.is_atom {
            rom_atoms.push((raw_hash, StringId(new_idx as u32)));
        }
        rom_strings.push(RomString {
            data_start,
            data_len,
            hash: cached_hash,
            array_index: record.array_index,
            one_byte,
            is_atom: record.is_atom,
        });
    }
    rom_atoms.sort_by_key(|&(hash, id)| (hash, id.index()));

    // 4. Internals.
    let mut rom_internals: Vec<RomInternal> = Vec::with_capacity(int_live.len());
    let mut internal_slots: Vec<Value> = Vec::new();
    for &old_idx in &int_live {
        let internal = runtime.heap.payloads.internals.get(old_idx);
        if !matches!(internal.data, InternalData::None) {
            return Err(RomExportError::UnsupportedState(
                "non-empty InternalData in ROM realm",
            ));
        }
        let slots_start = u32::try_from(internal_slots.len())
            .map_err(|_| RomExportError::LimitExceeded("internal slots"))?;
        let slots_len = u32::try_from(internal.slots.len())
            .map_err(|_| RomExportError::LimitExceeded("internal slot count"))?;
        internal_slots.extend(internal.slots.iter().copied().map(&map_value));
        rom_internals.push(RomInternal {
            tag: internal.tag,
            slots_start,
            slots_len,
        });
    }

    // 5. Shape roots, sorted deterministically.
    let mut shape_roots: Vec<(u32, ObjectKind, ShapeId)> = runtime
        .heap
        .shape_roots
        .iter()
        .map(|(&(proto, kind), &shape)| (map_obj_raw(proto), kind, map_shape(shape)))
        .collect();
    shape_roots.sort_by_key(|&(proto, kind, _)| (proto, kind as u8));

    // 6. Prototypes and dependents, sorted deterministically.
    let mut proto_entries: Vec<(ObjectId, Vec<ObjectId>)> = runtime
        .heap
        .prototypes
        .iter()
        .map(|(&obj, info)| {
            let mut deps: Vec<ObjectId> = info.dependents.iter().copied().map(&map_obj).collect();
            deps.sort_by_key(|d| d.index());
            deps.dedup();
            (map_obj(obj), deps)
        })
        .collect();
    proto_entries.sort_by_key(|(obj, _)| obj.index());
    let mut rom_prototypes: Vec<RomPrototype> = Vec::with_capacity(proto_entries.len());
    let mut prototype_dependents: Vec<ObjectId> = Vec::new();
    for (object, deps) in proto_entries {
        if deps.is_empty() {
            continue;
        }
        let dependents_start = u32::try_from(prototype_dependents.len())
            .map_err(|_| RomExportError::LimitExceeded("prototype dependents"))?;
        let dependents_len = u32::try_from(deps.len())
            .map_err(|_| RomExportError::LimitExceeded("prototype dependent count"))?;
        prototype_dependents.extend(deps);
        rom_prototypes.push(RomPrototype {
            object,
            dependents_start,
            dependents_len,
        });
    }

    // 7. Emit deterministic Rust source.
    let mut out = String::with_capacity(256 * 1024);
    writeln!(
        out,
        "// @generated by oxide_core::rom::export_rom_rust — DO NOT EDIT."
    )
    .unwrap();
    writeln!(out, "#[allow(clippy::all, dead_code)]").unwrap();
    writeln!(out, "mod __rom_realm_data {{").unwrap();
    writeln!(out, "    use oxide_core::heap::object::{{FunctionRecord, InternalTag, ObjectHeader, ObjectKind}};").unwrap();
    writeln!(out, "    use oxide_core::heap::symbol::SymbolRecord;").unwrap();
    writeln!(out, "    use oxide_core::rom::{{ctor::*, RomInternal, RomLookupEntry, RomPrototype, RomRealm, RomRegExpFlagCache, RomShape, RomString, RomTransition, FORMAT_VERSION}};").unwrap();
    writeln!(
        out,
        "    use oxide_core::shape::{{DictEntry, ValidityCell}};"
    )
    .unwrap();
    writeln!(
        out,
        "    use oxide_core::value::{{ObjectId, ShapeId, StringId, Value}};"
    )
    .unwrap();
    writeln!(out).unwrap();

    // OBJECTS
    writeln!(
        out,
        "    static OBJECTS: [ObjectHeader; {}] = [",
        rom_objects.len()
    )
    .unwrap();
    for h in &rom_objects {
        writeln!(
            out,
            "        header(ObjectKind::{:?}, {}, {}, {}, {}, {}, {}, {}),",
            h.kind,
            h.shape.index(),
            h.slots_start,
            h.slots_log,
            h.elements_start,
            h.elements_log,
            h.payload,
            h.flags
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // SHAPES
    writeln!(
        out,
        "    static SHAPES: [RomShape; {}] = [",
        rom_shapes.len()
    )
    .unwrap();
    for s in &rom_shapes {
        writeln!(
            out,
            "        RomShape {{ parent: {}, key: key({}), flags: flags({}), slot: {}, count: {}, width: {}, prototype: {}, kind: ObjectKind::{:?}, is_dictionary: {}, transitions_start: {}, transitions_len: {}, lookup_start: {}, lookup_len: {}, dict_start: {}, dict_len: {}, dict_next_slot: {} }},",
            s.parent,
            s.key.raw(),
            s.flags.bits(),
            s.slot,
            s.count,
            s.width,
            s.prototype,
            s.kind,
            s.is_dictionary,
            s.transitions_start,
            s.transitions_len,
            s.lookup_start,
            s.lookup_len,
            s.dict_start,
            s.dict_len,
            s.dict_next_slot,
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // SHAPE_TRANSITIONS
    writeln!(
        out,
        "    static SHAPE_TRANSITIONS: [RomTransition; {}] = [",
        rom_transitions.len()
    )
    .unwrap();
    for t in &rom_transitions {
        writeln!(
            out,
            "        RomTransition {{ key: key({}), flags: flags({}), child: shape_id({}) }},",
            t.key.raw(),
            t.flags.bits(),
            t.child.index()
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // SHAPE_LOOKUPS
    writeln!(
        out,
        "    static SHAPE_LOOKUPS: [RomLookupEntry; {}] = [",
        rom_lookups.len()
    )
    .unwrap();
    for e in &rom_lookups {
        writeln!(
            out,
            "        RomLookupEntry {{ key: key({}), slot: {}, flags: flags({}) }},",
            e.key.raw(),
            e.slot,
            e.flags.bits()
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // DICT_ENTRIES
    writeln!(
        out,
        "    static DICT_ENTRIES: [DictEntry; {}] = [",
        rom_dict_entries.len()
    )
    .unwrap();
    for e in &rom_dict_entries {
        writeln!(
            out,
            "        DictEntry {{ key: key({}), flags: flags({}), slot: {} }},",
            e.key.raw(),
            e.flags.bits(),
            e.slot
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // STRINGS
    writeln!(
        out,
        "    static STRINGS: [RomString; {}] = [",
        rom_strings.len()
    )
    .unwrap();
    for s in &rom_strings {
        writeln!(
            out,
            "        RomString {{ data_start: {}, data_len: {}, hash: {}, array_index: {}, one_byte: {}, is_atom: {} }},",
            s.data_start, s.data_len, s.hash, s.array_index, s.one_byte, s.is_atom
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // STRING_BYTES
    writeln!(
        out,
        "    static STRING_BYTES: [u8; {}] = [",
        string_bytes.len()
    )
    .unwrap();
    for chunk in string_bytes.chunks(16) {
        write!(out, "       ").unwrap();
        for &b in chunk {
            write!(out, " {b},").unwrap();
        }
        writeln!(out).unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // STRING_UNITS
    writeln!(
        out,
        "    static STRING_UNITS: [u16; {}] = [",
        string_units.len()
    )
    .unwrap();
    for chunk in string_units.chunks(12) {
        write!(out, "       ").unwrap();
        for &u in chunk {
            write!(out, " {u},").unwrap();
        }
        writeln!(out).unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // SYMBOLS
    writeln!(
        out,
        "    static SYMBOLS: [SymbolRecord; {}] = [",
        sym_live.len()
    )
    .unwrap();
    for &old_idx in &sym_live {
        let s = runtime.heap.symbols.get(old_idx);
        let desc = if s.description == NONE {
            NONE
        } else {
            str_map[s.description as usize]
        };
        writeln!(
            out,
            "        SymbolRecord {{ description: {}, private: {} }},",
            desc, s.private
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // CELLS
    writeln!(out, "    static CELLS: [ValidityCell; 1] = [").unwrap();
    writeln!(out, "        ValidityCell {{ valid: true }},").unwrap();
    writeln!(out, "    ];").unwrap();

    // FUNCTIONS
    writeln!(
        out,
        "    static FUNCTIONS: [FunctionRecord; {}] = [",
        fn_live.len()
    )
    .unwrap();
    for &old_idx in &fn_live {
        let f = runtime.heap.payloads.functions.get(old_idx);
        writeln!(
            out,
            "        FunctionRecord {{ scope: {}, bytecode: {}, native: {}, home_object: {}, fields: {} }},",
            map_obj_raw(f.scope),
            f.bytecode,
            f.native,
            map_obj_raw(f.home_object),
            map_obj_raw(f.fields)
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // INTERNALS
    writeln!(
        out,
        "    static INTERNALS: [RomInternal; {}] = [",
        rom_internals.len()
    )
    .unwrap();
    for i in &rom_internals {
        writeln!(
            out,
            "        RomInternal {{ tag: InternalTag::{:?}, slots_start: {}, slots_len: {} }},",
            i.tag, i.slots_start, i.slots_len
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // INTERNAL_SLOTS
    writeln!(
        out,
        "    static INTERNAL_SLOTS: [Value; {}] = [",
        internal_slots.len()
    )
    .unwrap();
    for &v in &internal_slots {
        writeln!(out, "        val({:#018x}),", v.bits()).unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // VALUES
    writeln!(out, "    static VALUES: [Value; {}] = [", rom_values.len()).unwrap();
    for chunk in rom_values.chunks(4) {
        write!(out, "       ").unwrap();
        for &v in chunk {
            write!(out, " val({:#018x}),", v.bits()).unwrap();
        }
        writeln!(out).unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // ATOMS
    writeln!(
        out,
        "    static ATOMS: [(u32, StringId); {}] = [",
        rom_atoms.len()
    )
    .unwrap();
    for &(hash, id) in &rom_atoms {
        writeln!(out, "        ({hash}, str_id({})),", id.index()).unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // SHAPE_ROOTS
    writeln!(
        out,
        "    static SHAPE_ROOTS: [(u32, ObjectKind, ShapeId); {}] = [",
        shape_roots.len()
    )
    .unwrap();
    for &(proto, kind, shape) in &shape_roots {
        writeln!(
            out,
            "        ({proto}, ObjectKind::{kind:?}, shape_id({})),",
            shape.index()
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // PROTOTYPES
    writeln!(
        out,
        "    static PROTOTYPES: [RomPrototype; {}] = [",
        rom_prototypes.len()
    )
    .unwrap();
    for p in &rom_prototypes {
        writeln!(
            out,
            "        RomPrototype {{ object: obj({}), dependents_start: {}, dependents_len: {} }},",
            p.object.index(),
            p.dependents_start,
            p.dependents_len
        )
        .unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // PROTOTYPE_DEPENDENTS
    writeln!(
        out,
        "    static PROTOTYPE_DEPENDENTS: [ObjectId; {}] = [",
        prototype_dependents.len()
    )
    .unwrap();
    for chunk in prototype_dependents.chunks(8) {
        write!(out, "       ").unwrap();
        for &d in chunk {
            write!(out, " obj({}),", d.index()).unwrap();
        }
        writeln!(out).unwrap();
    }
    writeln!(out, "    ];").unwrap();

    // REALM
    writeln!(out, "    pub static REALM: RomRealm = RomRealm {{").unwrap();
    writeln!(out, "        format_version: FORMAT_VERSION,").unwrap();
    writeln!(out, "        native_count: {},", Native::ALL.len()).unwrap();
    writeln!(
        out,
        "        global: obj({}),",
        map_obj(runtime.realm.global()).index()
    )
    .unwrap();

    write!(out, "        intrinsics: [").unwrap();
    for &intrinsic in Intrinsic::ALL {
        write!(
            out,
            "obj({}), ",
            map_obj(runtime.realm.intrinsic(intrinsic)).index()
        )
        .unwrap();
    }
    writeln!(out, "],").unwrap();

    write!(out, "        names: [").unwrap();
    for id in runtime.realm.names.to_array() {
        write!(out, "{}, ", str_map[id as usize]).unwrap();
    }
    writeln!(out, "],").unwrap();

    write!(out, "        symbols_well_known: [").unwrap();
    for id in runtime.realm.symbols.to_array() {
        write!(out, "{}, ", sym_map[id as usize]).unwrap();
    }
    writeln!(out, "],").unwrap();

    writeln!(
        out,
        "        brand: sym({}),",
        map_sym(runtime.realm.brand).index()
    )
    .unwrap();

    match runtime.realm.regexp_flags.get() {
        Some(cache) => {
            writeln!(out, "        regexp_flags: Some(RomRegExpFlagCache {{").unwrap();
            writeln!(
                out,
                "            shape: shape_id({}),",
                map_shape(cache.shape).index()
            )
            .unwrap();
            writeln!(out, "            slots: {:?},", cache.slots).unwrap();
            write!(out, "            getters: [").unwrap();
            for g in cache.getters {
                write!(out, "obj({}), ", map_obj(g).index()).unwrap();
            }
            writeln!(out, "],").unwrap();
            write!(out, "            keys: [").unwrap();
            for k in cache.keys {
                write!(out, "key({}), ", map_key(k).raw()).unwrap();
            }
            writeln!(out, "],").unwrap();
            writeln!(out, "            exec_slot: {},", cache.exec_slot).unwrap();
            writeln!(
                out,
                "            exec: obj({}),",
                map_obj(cache.exec).index()
            )
            .unwrap();
            write!(out, "            symbol_slots: [").unwrap();
            for (s, slot) in cache.symbol_slots {
                write!(out, "(sym({}), {slot}), ", map_sym(s).index()).unwrap();
            }
            writeln!(out, "],").unwrap();
            writeln!(out, "        }}),").unwrap();
        }
        None => {
            writeln!(out, "        regexp_flags: None,").unwrap();
        }
    }

    writeln!(
        out,
        "        holes_writable: {},",
        runtime.heap.holes_writable
    )
    .unwrap();
    writeln!(out, "        objects: &OBJECTS,").unwrap();
    writeln!(out, "        shapes: &SHAPES,").unwrap();
    writeln!(out, "        shape_transitions: &SHAPE_TRANSITIONS,").unwrap();
    writeln!(out, "        shape_lookups: &SHAPE_LOOKUPS,").unwrap();
    writeln!(out, "        dict_entries: &DICT_ENTRIES,").unwrap();
    writeln!(out, "        strings: &STRINGS,").unwrap();
    writeln!(out, "        string_bytes: &STRING_BYTES,").unwrap();
    writeln!(out, "        string_units: &STRING_UNITS,").unwrap();
    writeln!(out, "        symbols: &SYMBOLS,").unwrap();
    writeln!(out, "        cells: &CELLS,").unwrap();
    writeln!(out, "        functions: &FUNCTIONS,").unwrap();
    writeln!(out, "        internals: &INTERNALS,").unwrap();
    writeln!(out, "        internal_slots: &INTERNAL_SLOTS,").unwrap();
    writeln!(out, "        values: &VALUES,").unwrap();
    writeln!(out, "        atoms: &ATOMS,").unwrap();
    writeln!(out, "        shape_roots: &SHAPE_ROOTS,").unwrap();
    writeln!(out, "        prototypes: &PROTOTYPES,").unwrap();
    writeln!(out, "        prototype_dependents: &PROTOTYPE_DEPENDENTS,").unwrap();
    writeln!(out, "    }};").unwrap();
    writeln!(out, "}}").unwrap();
    writeln!(
        out,
        "pub static {static_name}: oxide_core::rom::RomRealm = __rom_realm_data::REALM;"
    )
    .unwrap();

    Ok(out)
}
