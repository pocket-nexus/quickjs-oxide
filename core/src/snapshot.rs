//! Position-independent heap snapshots (`.oxs`): serializes a quiescent
//! [`Runtime`] — every arena, compacted value heap, code store, regular
//! expression table, and realm — so a warm runtime can load directly in place
//! of [`Runtime::new`] and setup scripts.
//!
//! Because every cross-record reference in the core is a `u32` index rather
//! than a pointer, records are written at their exact indices without
//! relocation. Derived hash tables (`atoms`, `shape_roots`, `transitions`) and
//! empty inline caches are rebuilt on load.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::OnceCell;
use core::fmt;

use crate::builtins::RegExpFlagCache;
use crate::bytecode::image::ENGINE_FINGERPRINT;
use crate::bytecode::{
    Capture, CodeStore, CodeUnit, CodeUnitId, DebugInfo, Handler, Insn, Opcode, SourcePosition,
    validate,
};
use crate::heap::arena::{Arena, Record};
use crate::heap::atom::{AtomTable, PropertyKey};
use crate::heap::bigint::BigIntRecord;
use crate::heap::buffer::{Buffer, ElementKind, SharedBytes, Store as BufferStore, View};
use crate::heap::code::DynamicUnits;
use crate::heap::gc::{GcState, Roots};
use crate::heap::hash::{FxHashMap, FxHashSet};
use crate::heap::object::{
    FunctionBytecode, FunctionRecord, Internal, InternalData, InternalTag, NONE, ObjectHeader,
    ObjectKind, PayloadArenas, SavedFrame,
};
#[cfg(feature = "snapshot-encode")]
use crate::heap::string::StringSlice;
use crate::heap::string::{AtomKeep, StringRecord, StringRepr};
use crate::heap::symbol::SymbolRecord;
use crate::heap::table::Table;
use crate::heap::values::{Range, ValueHeap};
use crate::heap::{AtomMode, CLOSURE_SHAPES, Heap};
use crate::host::Host;
use crate::runtime::{Intrinsic, Names, Realm, Runtime, RuntimeOptions, WellKnown};
use crate::shape::{
    DictEntry, Dictionary, PropertyFlags, PrototypeInfo, Shape, Transitions, ValidityCell,
};
use crate::value::{ObjectId, ShapeId, StringId, SymbolId, ValidityCellId, Value};
use crate::vm::ic::IcStore;
use crate::vm::regexp::{RegExpRecord, RegExpStore};
use crate::vm::{Services, VmStack};

const MAGIC: &[u8; 4] = b"OXSN";
const VERSION: u16 = 1;
const HEADER_SIZE: u16 = 24;

fn fingerprint() -> u64 {
    u64::from_str_radix(ENGINE_FINGERPRINT, 16).expect("build script emitted a hex fingerprint")
}

/// Options controlling snapshot creation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Drop function source text (`Function.prototype.toString`) from code units.
    pub strip_source: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    Format,
    Version(u16),
    Fingerprint,
    Checksum,
    Malformed,
    NotQuiescent(&'static str),
    Unsupported(&'static str),
    TooLarge,
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format => f.write_str("invalid Oxide heap snapshot header"),
            Self::Version(version) => {
                write!(f, "unsupported Oxide heap snapshot version {version}")
            }
            Self::Fingerprint => {
                f.write_str("Oxide heap snapshot engine fingerprint does not match")
            }
            Self::Checksum => f.write_str("Oxide heap snapshot checksum does not match"),
            Self::Malformed => f.write_str("malformed Oxide heap snapshot"),
            Self::NotQuiescent(reason) => write!(f, "runtime is not quiescent: {reason}"),
            Self::Unsupported(what) => write!(f, "snapshot does not support {what}"),
            Self::TooLarge => f.write_str("Oxide heap snapshot is too large"),
        }
    }
}

impl core::error::Error for SnapshotError {}

// ---- binary codec ----

#[cfg(feature = "snapshot-encode")]
#[derive(Default)]
struct Writer(Vec<u8>);

#[cfg(feature = "snapshot-encode")]
impl Writer {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn count(&mut self, count: usize) -> Result<(), SnapshotError> {
        self.u32(u32::try_from(count).map_err(|_| SnapshotError::TooLarge)?);
        Ok(())
    }

    fn blob(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        self.count(bytes.len())?;
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn opt_u32(&mut self, value: Option<u32>) {
        match value {
            Some(v) => {
                self.u8(1);
                self.u32(v);
            }
            None => self.u8(0),
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], SnapshotError> {
        let (head, tail) = self
            .0
            .split_at_checked(count)
            .ok_or(SnapshotError::Malformed)?;
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, SnapshotError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(SnapshotError::Malformed),
        }
    }

    fn u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn count(&mut self, width: usize) -> Result<usize, SnapshotError> {
        let count = self.u32()? as usize;
        if width > 0 && count > self.0.len() / width {
            return Err(SnapshotError::Malformed);
        }
        Ok(count)
    }

    fn blob(&mut self) -> Result<&'a [u8], SnapshotError> {
        let count = self.count(1)?;
        self.take(count)
    }

    fn text(&mut self) -> Result<&'a str, SnapshotError> {
        core::str::from_utf8(self.blob()?).map_err(|_| SnapshotError::Malformed)
    }

    fn opt_u32(&mut self) -> Result<Option<u32>, SnapshotError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u32()?)),
            _ => Err(SnapshotError::Malformed),
        }
    }
}

fn checksum(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut index = 0;
        while index < table.len() {
            let mut crc = index as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
                bit += 1;
            }
            table[index] = crc;
            index += 1;
        }
        table
    };
    !bytes.iter().fold(!0, |crc, &byte| {
        (crc >> 8) ^ TABLE[((crc as u8) ^ byte) as usize]
    })
}

fn object_kind_from_u8(raw: u8) -> Result<ObjectKind, SnapshotError> {
    Ok(match raw {
        0 => ObjectKind::Ordinary,
        1 => ObjectKind::Array,
        2 => ObjectKind::Function,
        3 => ObjectKind::Scope,
        4 => ObjectKind::GlobalObject,
        5 => ObjectKind::Arguments,
        6 => ObjectKind::RegExp,
        7 => ObjectKind::ForInIterator,
        8 => ObjectKind::Native,
        9 => ObjectKind::StringWrapper,
        10 => ObjectKind::NumberWrapper,
        11 => ObjectKind::BooleanWrapper,
        12 => ObjectKind::SymbolWrapper,
        13 => ObjectKind::BigIntWrapper,
        14 => ObjectKind::Date,
        15 => ObjectKind::BoundFunction,
        16 => ObjectKind::Proxy,
        17 => ObjectKind::TypedArray,
        18 => ObjectKind::ModuleNamespace,
        19 => ObjectKind::Builtin,
        20 => ObjectKind::Free,
        _ => return Err(SnapshotError::Malformed),
    })
}

#[cfg(feature = "snapshot-encode")]
fn internal_tag_to_u8(tag: InternalTag) -> u8 {
    match tag {
        InternalTag::None => 0,
        InternalTag::ArrayIterator => 1,
        InternalTag::StringIterator => 2,
        InternalTag::MapIterator => 3,
        InternalTag::SetIterator => 4,
        InternalTag::RegExpStringIterator => 5,
        InternalTag::IteratorHelper => 6,
        InternalTag::WrapForValidIterator => 7,
        InternalTag::AsyncFromSyncIterator => 8,
        InternalTag::Promise => 9,
        InternalTag::PromiseReaction => 10,
        InternalTag::Map => 11,
        InternalTag::Set => 12,
        InternalTag::WeakMap => 13,
        InternalTag::WeakSet => 14,
        InternalTag::WeakRef => 15,
        InternalTag::FinalizationRegistry => 16,
        InternalTag::Generator => 17,
        InternalTag::AsyncGenerator => 18,
        InternalTag::AsyncFunction => 19,
        InternalTag::ArrayBuffer => 20,
        InternalTag::SharedArrayBuffer => 21,
        InternalTag::TypedArray => 22,
        InternalTag::DataView => 23,
        InternalTag::ModuleNamespace => 24,
        InternalTag::NativeData => 25,
        InternalTag::HtmlDda => 26,
        InternalTag::RawJson => 27,
        InternalTag::Module => 28,
        InternalTag::Iterator => 29,
        InternalTag::HostData => 30,
    }
}

fn internal_tag_from_u8(raw: u8) -> Result<InternalTag, SnapshotError> {
    Ok(match raw {
        0 => InternalTag::None,
        1 => InternalTag::ArrayIterator,
        2 => InternalTag::StringIterator,
        3 => InternalTag::MapIterator,
        4 => InternalTag::SetIterator,
        5 => InternalTag::RegExpStringIterator,
        6 => InternalTag::IteratorHelper,
        7 => InternalTag::WrapForValidIterator,
        8 => InternalTag::AsyncFromSyncIterator,
        9 => InternalTag::Promise,
        10 => InternalTag::PromiseReaction,
        11 => InternalTag::Map,
        12 => InternalTag::Set,
        13 => InternalTag::WeakMap,
        14 => InternalTag::WeakSet,
        15 => InternalTag::WeakRef,
        16 => InternalTag::FinalizationRegistry,
        17 => InternalTag::Generator,
        18 => InternalTag::AsyncGenerator,
        19 => InternalTag::AsyncFunction,
        20 => InternalTag::ArrayBuffer,
        21 => InternalTag::SharedArrayBuffer,
        22 => InternalTag::TypedArray,
        23 => InternalTag::DataView,
        24 => InternalTag::ModuleNamespace,
        25 => InternalTag::NativeData,
        26 => InternalTag::HtmlDda,
        27 => InternalTag::RawJson,
        28 => InternalTag::Module,
        29 => InternalTag::Iterator,
        30 => InternalTag::HostData,
        _ => return Err(SnapshotError::Malformed),
    })
}

#[cfg(feature = "snapshot-encode")]
fn write_arena<T: Record>(
    w: &mut Writer,
    arena: &Arena<T>,
    mut write_item: impl FnMut(&mut Writer, &T) -> Result<(), SnapshotError>,
) -> Result<(), SnapshotError> {
    w.count(arena.slot_count())?;
    let words = arena.live_words();
    w.count(words.len())?;
    for &word in words {
        w.u64(word);
    }
    w.count(arena.live_count())?;
    for index in arena.live_indices() {
        write_item(w, arena.get(index))?;
    }
    Ok(())
}

fn read_arena<T: Record>(
    r: &mut Reader<'_>,
    mut read_item: impl FnMut(&mut Reader<'_>) -> Result<T, SnapshotError>,
) -> Result<Arena<T>, SnapshotError> {
    let slot_count = r.count(0)?;
    let expected_words = slot_count.div_ceil(64);
    let word_count = r.count(8)?;
    if word_count != expected_words {
        return Err(SnapshotError::Malformed);
    }
    let mut live = Vec::with_capacity(word_count);
    for _ in 0..word_count {
        live.push(r.u64()?);
    }
    // Reject any live bits set past `slot_count`.
    if let Some(&last) = live.last() {
        let rem = slot_count % 64;
        if rem != 0 && (last >> rem) != 0 {
            return Err(SnapshotError::Malformed);
        }
    }
    let live_count = r.count(0)?;
    let bitmap_ones: usize = live.iter().map(|w| w.count_ones() as usize).sum();
    if live_count != bitmap_ones {
        return Err(SnapshotError::Malformed);
    }
    let mut records = Vec::with_capacity(live_count);
    for (word_idx, &bits) in live.iter().enumerate() {
        let mut bits = bits;
        while bits != 0 {
            let low = bits.trailing_zeros();
            bits &= bits - 1;
            let index = word_idx as u32 * 64 + low;
            let record = read_item(r)?;
            records.push((index, record));
        }
    }
    Ok(Arena::from_snapshot(slot_count, live, records))
}

#[cfg(feature = "snapshot-encode")]
fn write_code_unit(
    w: &mut Writer,
    unit: &CodeUnit,
    strip_source: bool,
) -> Result<(), SnapshotError> {
    for value in [
        unit.register_count,
        unit.parameter_count,
        unit.local_count,
        unit.flags,
        unit.this_slots,
        unit.spill_register,
        unit.spill_slots,
        unit.length,
    ] {
        w.u16(value);
    }
    w.u8(unit.borrow_args);
    w.u32(unit.constant_count);
    w.u32(unit.ic_count);
    w.opt_u32(unit.name_atom.map(|id| id.0));
    w.blob(unit.debug.name.as_bytes())?;
    w.blob(unit.debug.filename.as_deref().unwrap_or("").as_bytes())?;
    let (line, column) = unit.debug.definition.unwrap_or_default();
    w.u32(line);
    w.u32(column);
    if strip_source {
        w.blob(&[])?;
    } else {
        w.blob(unit.source.as_deref().unwrap_or_default())?;
    }
    w.count(unit.code.len())?;
    for &insn in &unit.code {
        w.u8(insn.op as u8);
        w.u8(insn.a);
        w.u8(insn.b);
        w.u8(insn.c);
        w.u32(insn.imm);
    }
    w.count(unit.handlers.len())?;
    for h in &unit.handlers {
        w.u32(h.start);
        w.u32(h.end);
        w.u32(h.target);
        w.u16(h.register);
    }
    w.count(unit.children.len())?;
    for &child in &unit.children {
        w.u32(child.0);
    }
    w.count(unit.captures.len())?;
    for &capture in &unit.captures {
        let (tag, idx) = match capture {
            Capture::None => (0u8, 0u16),
            Capture::Register(i) => (1, i),
            Capture::Outer(i) => (2, i),
            Capture::Slot(i) => (3, i),
        };
        w.u8(tag);
        w.u16(idx);
    }
    w.count(unit.debug.positions.len())?;
    for p in &unit.debug.positions {
        w.u32(p.pc);
        w.u32(p.line);
        w.u32(p.column);
    }
    w.count(unit.direct_eval_sites.len())?;
    for &site in &unit.direct_eval_sites {
        w.u32(site);
    }
    w.count(unit.atoms.len())?;
    for &atom in &unit.atoms {
        w.u32(atom.0);
    }
    Ok(())
}

fn read_code_unit(r: &mut Reader<'_>) -> Result<CodeUnit, SnapshotError> {
    let register_count = r.u16()?;
    let parameter_count = r.u16()?;
    let local_count = r.u16()?;
    let flags = r.u16()?;
    let this_slots = r.u16()?;
    let spill_register = r.u16()?;
    let spill_slots = r.u16()?;
    let length = r.u16()?;
    let borrow_args = r.u8()?;
    let constant_count = r.u32()?;
    let ic_count = r.u32()?;
    let name_atom = r.opt_u32()?.map(StringId);
    let name: Box<str> = Box::from(r.text()?);
    let filename_text = r.text()?;
    let filename = (!filename_text.is_empty()).then(|| Rc::<str>::from(filename_text));
    let line = r.u32()?;
    let column = r.u32()?;
    let source_bytes = r.blob()?;
    let source = (!source_bytes.is_empty()).then(|| Box::from(source_bytes));

    let code_len = r.count(8)?;
    let mut code = Vec::with_capacity(code_len);
    for _ in 0..code_len {
        let op = *Opcode::ALL
            .get(r.u8()? as usize)
            .ok_or(SnapshotError::Malformed)?;
        let a = r.u8()?;
        let b = r.u8()?;
        let c = r.u8()?;
        let imm = r.u32()?;
        code.push(Insn::new(op, a, b, c, imm));
    }
    let handler_len = r.count(14)?;
    let mut handlers = Vec::with_capacity(handler_len);
    for _ in 0..handler_len {
        handlers.push(Handler {
            start: r.u32()?,
            end: r.u32()?,
            target: r.u32()?,
            register: r.u16()?,
        });
    }
    let child_len = r.count(4)?;
    let mut children = Vec::with_capacity(child_len);
    for _ in 0..child_len {
        children.push(CodeUnitId(r.u32()?));
    }
    let cap_len = r.count(3)?;
    let mut captures = Vec::with_capacity(cap_len);
    for _ in 0..cap_len {
        let tag = r.u8()?;
        let idx = r.u16()?;
        captures.push(match tag {
            0 if idx == 0 => Capture::None,
            1 => Capture::Register(idx),
            2 => Capture::Outer(idx),
            3 => Capture::Slot(idx),
            _ => return Err(SnapshotError::Malformed),
        });
    }
    let pos_len = r.count(12)?;
    let mut positions = Vec::with_capacity(pos_len);
    for _ in 0..pos_len {
        positions.push(SourcePosition {
            pc: r.u32()?,
            line: r.u32()?,
            column: r.u32()?,
        });
    }
    let eval_len = r.count(4)?;
    let mut direct_eval_sites = Vec::with_capacity(eval_len);
    for _ in 0..eval_len {
        direct_eval_sites.push(r.u32()?);
    }
    let atom_len = r.count(4)?;
    let mut atoms = Vec::with_capacity(atom_len);
    for _ in 0..atom_len {
        atoms.push(StringId(r.u32()?));
    }
    Ok(CodeUnit {
        code: code.into(),
        handlers: handlers.into(),
        register_count,
        parameter_count,
        local_count,
        flags,
        borrow_args,
        perceus_flags: 0,
        this_slots,
        constant_count,
        spill_register,
        spill_slots,
        ic_base: 0,
        ic_count,
        children: children.into(),
        captures: captures.into(),
        debug: DebugInfo {
            name,
            filename,
            positions: positions.into(),
            definition: (line != 0 || column != 0).then_some((line, column)),
        },
        name_atom,
        length,
        source,
        direct_eval_sites: direct_eval_sites.into(),
        atoms: atoms.into(),
        packed_schemas: Box::new([]),
    })
}

#[cfg(feature = "snapshot-encode")]
fn write_internal(w: &mut Writer, internal: &Internal) -> Result<(), SnapshotError> {
    w.u8(internal_tag_to_u8(internal.tag));
    w.count(internal.slots.len())?;
    for &slot in &internal.slots {
        w.u64(slot.bits());
    }
    match &internal.data {
        InternalData::None => w.u8(0),
        InternalData::Bytes(bytes) => {
            w.u8(1);
            w.blob(bytes)?;
        }
        InternalData::Frame(frame) => {
            w.u8(2);
            w.u32(frame.unit);
            w.u32(frame.bytecode);
            w.u32(frame.pc);
            w.u32(frame.argc);
            w.u8(frame.state);
        }
        InternalData::Table(table) => {
            w.u8(3);
            let (width, index, hashes, live) = table.snapshot_parts();
            w.count(width)?;
            w.count(live)?;
            w.count(index.len())?;
            for &bucket in index {
                w.u32(bucket);
            }
            w.count(hashes.len())?;
            for &h in hashes {
                w.u32(h);
            }
        }
        InternalData::Cursor(cursor) => {
            w.u8(4);
            w.u32(cursor.get());
        }
        InternalData::Buffer(buffer) => {
            w.u8(5);
            w.bool(buffer.detached);
            w.bool(buffer.is_shared());
            w.opt_u32(buffer.max().map(|m| m as u32));
            match &buffer.store {
                BufferStore::Owned(bytes) => w.blob(bytes)?,
                BufferStore::Static(bytes) => w.blob(bytes)?,
                BufferStore::Shared(shared) => {
                    let len = shared.len();
                    w.count(len)?;
                    for i in 0..len {
                        w.u8(shared.byte(i).load(core::sync::atomic::Ordering::SeqCst));
                    }
                }
            }
        }
        InternalData::View(view) => {
            w.u8(6);
            w.u8(view.kind as u8);
            w.u32(view.byte_offset() as u32);
            w.opt_u32(view.length().map(|l| l as u32));
        }
        InternalData::Exports(keys) => {
            w.u8(7);
            w.count(keys.len())?;
            for &key in keys {
                w.u32(key.raw());
            }
        }
        InternalData::Module(_) => return Err(SnapshotError::Unsupported("module records")),
        InternalData::HostFn(_) => return Err(SnapshotError::Unsupported("host functions")),
        InternalData::HostData(_) => return Err(SnapshotError::Unsupported("host data")),
    }
    Ok(())
}

fn read_internal(r: &mut Reader<'_>) -> Result<Internal, SnapshotError> {
    let tag = internal_tag_from_u8(r.u8()?)?;
    let slot_len = r.count(8)?;
    let mut slots = Vec::with_capacity(slot_len);
    for _ in 0..slot_len {
        slots.push(Value::from_raw(r.u64()?));
    }
    let data = match r.u8()? {
        0 => InternalData::None,
        1 => InternalData::Bytes(r.blob()?.to_vec()),
        2 => InternalData::Frame(SavedFrame {
            unit: r.u32()?,
            bytecode: r.u32()?,
            pc: r.u32()?,
            argc: r.u32()?,
            state: r.u8()?,
        }),
        3 => {
            let width = r.count(0)?;
            let live = r.count(0)?;
            let idx_len = r.count(4)?;
            let mut index = Vec::with_capacity(idx_len);
            for _ in 0..idx_len {
                index.push(r.u32()?);
            }
            let hash_len = r.count(4)?;
            let mut hashes = Vec::with_capacity(hash_len);
            for _ in 0..hash_len {
                hashes.push(r.u32()?);
            }
            InternalData::Table(Box::new(Table::from_snapshot(width, index, hashes, live)))
        }
        4 => InternalData::Cursor(Rc::new(core::cell::Cell::new(r.u32()?))),
        5 => {
            let detached = r.bool()?;
            let shared = r.bool()?;
            let max = r.opt_u32()?.map(|m| m as usize);
            let bytes = r.blob()?;
            let store = if shared {
                let cap = max.unwrap_or(bytes.len()).max(bytes.len());
                let sb = SharedBytes::new(bytes.len(), cap);
                for (i, &b) in bytes.iter().enumerate() {
                    sb.byte(i).store(b, core::sync::atomic::Ordering::SeqCst);
                }
                BufferStore::Shared(sb)
            } else {
                BufferStore::Owned(bytes.to_vec())
            };
            InternalData::Buffer(Buffer::new(store, detached, max))
        }
        6 => {
            let kind_idx = r.u8()?;
            if usize::from(kind_idx) >= ElementKind::ALL.len() {
                return Err(SnapshotError::Malformed);
            }
            let kind = ElementKind::from_index(kind_idx);
            let byte_offset = r.u32()? as usize;
            let length = r.opt_u32()?.map(|l| l as usize);
            InternalData::View(View::new(kind, byte_offset, length))
        }
        7 => {
            let len = r.count(4)?;
            let mut keys = Vec::with_capacity(len);
            for _ in 0..len {
                keys.push(PropertyKey::from_raw(r.u32()?));
            }
            InternalData::Exports(keys.into())
        }
        _ => return Err(SnapshotError::Malformed),
    };
    Ok(Internal { tag, slots, data })
}

impl Runtime {
    /// Serializes a quiescent runtime (realm, heap, code store, and regular
    /// expressions) into a position-independent `.oxs` snapshot.
    #[cfg(feature = "snapshot-encode")]
    pub fn snapshot(&mut self, options: SnapshotOptions) -> Result<Vec<u8>, SnapshotError> {
        if !self.heap.vm.frames.is_empty() {
            return Err(SnapshotError::NotQuiescent("active call frames"));
        }
        if !self.heap.jobs.is_empty() {
            return Err(SnapshotError::NotQuiescent("pending promise jobs"));
        }
        if !self.heap.kept.is_empty() {
            return Err(SnapshotError::NotQuiescent("kept WeakRef objects"));
        }
        if self.heap.roots.handles.live_count() != 0 {
            return Err(SnapshotError::NotQuiescent("live embedder handles"));
        }
        if !self.heap.roots.stack.is_empty() {
            return Err(SnapshotError::NotQuiescent("active root stack"));
        }
        if self.heap.roots.linear.is_some() {
            return Err(SnapshotError::NotQuiescent("live linear state root"));
        }
        if !self.heap.modules.is_empty() {
            return Err(SnapshotError::Unsupported("loaded ES modules"));
        }

        // Collect garbage, flatten all remaining ropes, and compact ValueHeap
        // into a dense prefix `[0..top)` with zero fragmentation.
        self.heap.collect();
        let live_strings: Vec<u32> = self.heap.strings.live_indices().collect();
        for index in live_strings {
            let _ = self.heap.string(StringId(index));
        }
        self.heap.ropes.clear();
        self.heap.compact_values();

        let mut body = Writer::default();

        // 1. ValueHeap (packed `[0..top)`).
        let values = self.heap.values.snapshot_values();
        body.count(values.len())?;
        for &value in values {
            body.u64(value.bits());
        }

        // 2. Objects arena.
        write_arena(&mut body, &self.heap.objects, |w, h| {
            w.u32(h.shape.0);
            w.u32(h.slots_start);
            w.u32(h.elements_start);
            w.u32(h.payload);
            w.u8(h.slots_log);
            w.u8(h.elements_log);
            w.u8(h.kind as u8);
            w.u8(h.flags);
            Ok(())
        })?;

        // 3. Shapes arena (transitions and lazy lookup tables rebuilt on load).
        write_arena(&mut body, &self.heap.shapes, |w, s| {
            w.opt_u32(s.parent.map(|p| p.0));
            w.u32(s.key.raw());
            w.u8(s.flags.bits());
            w.u32(s.slot);
            w.u32(s.count);
            w.u32(s.width);
            w.opt_u32(s.prototype.map(|p| p.0));
            w.u8(s.kind as u8);
            w.u32(s.validity.0);
            match &s.dictionary {
                None => w.u8(0),
                Some(dict) => {
                    w.u8(1);
                    let entries: Vec<&DictEntry> = dict.entries().collect();
                    w.count(entries.len())?;
                    for entry in entries {
                        w.u32(entry.key.raw());
                        w.u8(entry.flags.bits());
                        w.u32(entry.slot);
                    }
                    let (next_slot, free_slots) = dict.snapshot_parts();
                    w.u32(next_slot);
                    w.count(free_slots.len())?;
                    for &slot in free_slots {
                        w.u32(slot);
                    }
                }
            }
            Ok(())
        })?;

        // 4. Strings arena (all flattened above).
        write_arena(&mut body, &self.heap.strings, |w, s| {
            match s.repr().as_slice() {
                StringSlice::OneByte(bytes) => {
                    w.u8(0);
                    w.blob(bytes)?;
                }
                StringSlice::TwoByte(units) => {
                    w.u8(1);
                    w.count(units.len())?;
                    for &u in units {
                        w.u16(u);
                    }
                }
            }
            w.u32(s.cached_hash());
            w.bool(s.is_atom);
            w.u8(match s.keep {
                AtomKeep::Weak => 0,
                AtomKeep::Held => 1,
                AtomKeep::Pinned => 2,
            });
            w.u32(s.array_index);
            Ok(())
        })?;

        // 5. Symbols, BigInts, Cells.
        write_arena(&mut body, &self.heap.symbols, |w, s| {
            w.u32(s.description);
            w.bool(s.private);
            Ok(())
        })?;
        write_arena(&mut body, &self.heap.bigints, |w, b| {
            w.bool(b.negative);
            w.count(b.limbs.len())?;
            for &limb in &b.limbs {
                w.u64(limb);
            }
            Ok(())
        })?;
        write_arena(&mut body, &self.heap.cells, |w, c| {
            w.bool(c.valid);
            Ok(())
        })?;

        // 6. Payload arenas: functions, bytecode, internals.
        write_arena(&mut body, &self.heap.payloads.functions, |w, f| {
            w.u32(f.scope);
            w.u32(f.bytecode);
            w.u32(f.native);
            w.u32(f.home_object);
            w.u32(f.fields);
            Ok(())
        })?;
        write_arena(&mut body, &self.heap.payloads.bytecode, |w, bc| {
            w.u32(bc.unit);
            w.u32(bc.constants.start);
            w.u32(bc.constants.len);
            w.u32(bc.constant_count);
            w.u32(bc.children.start);
            w.u32(bc.children.len);
            w.u32(bc.child_count);
            Ok(())
        })?;
        write_arena(&mut body, &self.heap.payloads.internals, write_internal)?;

        // 7. Static CodeStore and dynamic CodeUnits.
        body.count(self.code.len())?;
        for (_, unit) in self.code.units() {
            write_code_unit(&mut body, unit, options.strip_source)?;
        }
        let dyn_slots = self.heap.code.slot_count();
        body.count(dyn_slots)?;
        for i in 0..dyn_slots {
            match self.heap.code.slot_unit(i) {
                None => body.u8(0),
                Some(unit) => {
                    body.u8(1);
                    write_code_unit(&mut body, unit, options.strip_source)?;
                }
            }
        }

        // 8. RegExpStore (source + flags atoms per slot).
        let re_slots = self.heap.regexps.slot_count();
        body.count(re_slots)?;
        for i in 0..re_slots {
            match self.heap.regexps.slot_record(i) {
                None => body.u8(0),
                Some(rec) => {
                    body.u8(1);
                    body.u32(rec.source.0);
                    body.u32(rec.flags.0);
                }
            }
        }

        // 9. Prototypes map (sorted for determinism).
        let mut protos: Vec<(u32, Option<ValidityCellId>, Vec<u32>)> = self
            .heap
            .prototypes
            .iter()
            .map(|(obj, info)| {
                let mut deps: Vec<u32> = info.dependents.iter().map(|d| d.0).collect();
                deps.sort_unstable();
                (obj.0, info.cell, deps)
            })
            .collect();
        protos.sort_unstable_by_key(|p| p.0);
        body.count(protos.len())?;
        for (obj, cell, deps) in protos {
            body.u32(obj);
            body.opt_u32(cell.map(|c| c.0));
            body.count(deps.len())?;
            for d in deps {
                body.u32(d);
            }
        }

        // 10. Heap metadata & roots.
        body.count(self.heap.roots.fixed.len())?;
        for &val in &self.heap.roots.fixed {
            body.u64(val.bits());
        }
        body.count(self.heap.rejections.len())?;
        for &val in &self.heap.rejections {
            body.u64(val.bits());
        }
        let mut holey: Vec<u32> = self.heap.holey.iter().copied().collect();
        holey.sort_unstable();
        body.count(holey.len())?;
        for h in holey {
            body.u32(h);
        }
        for shape in self.heap.closure_shapes {
            body.opt_u32(shape.map(|s| s.0));
        }
        for shape in self.heap.pending_closure_shapes {
            body.opt_u32(shape.map(|s| s.0));
        }
        for shape in self.heap.arguments_shapes {
            body.opt_u32(shape.map(|s| s.0));
        }
        body.bool(self.heap.holes_writable);
        body.bool(self.heap.html_dda);
        body.u32(self.heap.global_generation);
        body.u64(self.heap.gc.stats.live_bytes as u64);

        // 11. Realm.
        body.u32(self.realm.global().0);
        let intrinsics = self.realm.intrinsics_raw();
        body.count(intrinsics.len())?;
        for id in intrinsics {
            body.u32(id.0);
        }
        body.u32(self.realm.lazy_installed_mask());
        let names = self.realm.names.to_vec();
        body.count(names.len())?;
        for id in names {
            body.u32(id.0);
        }
        let symbols = self.realm.symbols.to_vec();
        body.count(symbols.len())?;
        for id in symbols {
            body.u32(id.0);
        }
        body.u32(self.realm.brand.0);
        match self.realm.regexp_flags.get() {
            None => body.u8(0),
            Some(fc) => {
                body.u8(1);
                body.u32(fc.shape.0);
                for &s in &fc.slots {
                    body.u32(s);
                }
                for &g in &fc.getters {
                    body.u32(g.0);
                }
                for &k in &fc.keys {
                    body.u32(k.raw());
                }
                body.u32(fc.exec_slot);
                body.u32(fc.exec.0);
                for &(sym, slot) in &fc.symbol_slots {
                    body.u32(sym.0);
                    body.u32(slot);
                }
            }
        }
        match self.realm.regexp_instance_shape.get() {
            None => body.u8(0),
            Some((shape, slot)) => {
                body.u8(1);
                body.u32(shape.0);
                body.u32(slot);
            }
        }

        // 12. Symbol.for registry (sorted for determinism).
        let mut sym_reg: Vec<(&[u16], SymbolId)> = self
            .host
            .symbol_registry
            .iter()
            .map(|(k, &v)| (k.as_slice(), v))
            .collect();
        sym_reg.sort_unstable_by(|a, b| a.0.cmp(b.0));
        body.count(sym_reg.len())?;
        for (units, sym) in sym_reg {
            body.count(units.len())?;
            for &u in units {
                body.u16(u);
            }
            body.u32(sym.0);
        }

        let mut out = Writer(Vec::with_capacity(usize::from(HEADER_SIZE) + body.0.len()));
        out.0.extend_from_slice(MAGIC);
        out.u16(VERSION);
        out.u16(HEADER_SIZE);
        out.count(body.0.len())?;
        out.u64(fingerprint());
        out.u32(checksum(&body.0));
        out.0.extend_from_slice(&body.0);
        Ok(out.0)
    }

    /// Restores a runtime directly from a `.oxs` snapshot produced by the same
    /// build, skipping [`Runtime::new`] initialization.
    pub fn from_snapshot(
        bytes: &[u8],
        hooks: Option<Box<dyn Host>>,
        options: RuntimeOptions,
    ) -> Result<Runtime, SnapshotError> {
        let mut r = Reader(bytes);
        if r.take(4)? != MAGIC {
            return Err(SnapshotError::Format);
        }
        let version = r.u16()?;
        if version != VERSION {
            return Err(SnapshotError::Version(version));
        }
        if r.u16()? != HEADER_SIZE {
            return Err(SnapshotError::Format);
        }
        let body_len = r.u32()? as usize;
        if r.u64()? != fingerprint() {
            return Err(SnapshotError::Fingerprint);
        }
        let expected_crc = r.u32()?;
        if r.0.len() != body_len {
            return Err(SnapshotError::Malformed);
        }
        if checksum(r.0) != expected_crc {
            return Err(SnapshotError::Checksum);
        }

        // 1. ValueHeap.
        let val_count = r.count(8)?;
        let mut raw_values = Vec::with_capacity(val_count);
        for _ in 0..val_count {
            raw_values.push(Value::from_raw(r.u64()?));
        }
        let values = ValueHeap::from_snapshot(raw_values);

        // 2. Objects arena.
        let objects = read_arena(&mut r, |r| {
            let shape = ShapeId(r.u32()?);
            let slots_start = r.u32()?;
            let elements_start = r.u32()?;
            let payload = r.u32()?;
            let slots_log = r.u8()?;
            let elements_log = r.u8()?;
            let kind = object_kind_from_u8(r.u8()?)?;
            let flags = r.u8()?;
            Ok(ObjectHeader {
                shape,
                slots_start,
                elements_start,
                payload,
                slots_log,
                elements_log,
                kind,
                flags,
            })
        })?;

        // 3. Shapes arena.
        let mut shapes = read_arena(&mut r, |r| {
            let parent = r.opt_u32()?.map(ShapeId);
            let key = PropertyKey::from_raw(r.u32()?);
            let flags = PropertyFlags::from_raw(r.u8()?);
            let slot = r.u32()?;
            let count = r.u32()?;
            let width = r.u32()?;
            let prototype = r.opt_u32()?.map(ObjectId);
            let kind = object_kind_from_u8(r.u8()?)?;
            let validity = ValidityCellId(r.u32()?);
            let dictionary = match r.u8()? {
                0 => None,
                1 => {
                    let entry_count = r.count(9)?;
                    let mut entries = Vec::with_capacity(entry_count);
                    for _ in 0..entry_count {
                        entries.push(DictEntry {
                            key: PropertyKey::from_raw(r.u32()?),
                            flags: PropertyFlags::from_raw(r.u8()?),
                            slot: r.u32()?,
                        });
                    }
                    let next_slot = r.u32()?;
                    let free_len = r.count(4)?;
                    let mut free_slots = Vec::with_capacity(free_len);
                    for _ in 0..free_len {
                        free_slots.push(r.u32()?);
                    }
                    Some(Box::new(Dictionary::from_snapshot(
                        entries, next_slot, free_slots,
                    )))
                }
                _ => return Err(SnapshotError::Malformed),
            };
            Ok(Shape {
                parent,
                key,
                flags,
                slot,
                count,
                width,
                prototype,
                kind,
                transitions: Transitions::None,
                table: OnceCell::new(),
                validity,
                dictionary,
            })
        })?;

        // Rebuild shape_roots and shape transitions from parent links.
        let mut shape_roots = FxHashMap::default();
        let shape_indices: Vec<u32> = shapes.live_indices().collect();
        for index in shape_indices {
            let (parent, is_dict, proto, kind, key, flags) = {
                let s = shapes.get(index);
                (
                    s.parent,
                    s.is_dictionary(),
                    s.prototype,
                    s.kind,
                    s.key,
                    s.flags,
                )
            };
            if let Some(parent_id) = parent {
                if !shapes.is_live(parent_id.0) {
                    return Err(SnapshotError::Malformed);
                }
                shapes
                    .get_mut(parent_id.0)
                    .transitions
                    .insert(key, flags, ShapeId(index));
            } else if !is_dict {
                let proto_key = proto.map_or(NONE, |o| o.0);
                shape_roots.insert((proto_key, kind), ShapeId(index));
            }
        }

        // 4. Strings arena + rebuild AtomTable / pinned_atoms / held_atoms.
        let strings = read_arena(&mut r, |r| {
            let repr = match r.u8()? {
                0 => StringRepr::from_one_byte(r.blob()?),
                1 => {
                    let len = r.count(2)?;
                    let bytes = r.take(len * 2)?;
                    let mut units = Vec::with_capacity(len);
                    let (chunks, _) = bytes.as_chunks::<2>();
                    for &chunk in chunks {
                        units.push(u16::from_le_bytes(chunk));
                    }
                    StringRepr::from_two_byte(&units)
                }
                _ => return Err(SnapshotError::Malformed),
            };
            let hash = r.u32()?;
            let is_atom = r.bool()?;
            let keep = match r.u8()? {
                0 => AtomKeep::Weak,
                1 => AtomKeep::Held,
                2 => AtomKeep::Pinned,
                _ => return Err(SnapshotError::Malformed),
            };
            let array_index = r.u32()?;
            Ok(StringRecord::from_snapshot(
                repr,
                hash,
                is_atom,
                keep,
                array_index,
            ))
        })?;
        let mut atoms = AtomTable::default();
        let mut pinned_atoms = Vec::new();
        let mut held_atoms = Vec::new();
        for index in strings.live_indices() {
            let rec = strings.get(index);
            if rec.is_atom {
                let id = StringId(index);
                atoms.insert(rec.repr().content_hash(), id);
                match rec.keep {
                    AtomKeep::Pinned => pinned_atoms.push(id),
                    AtomKeep::Held => held_atoms.push(id),
                    AtomKeep::Weak => {}
                }
            }
        }

        // 5. Symbols, BigInts, Cells.
        let symbols = read_arena(&mut r, |r| {
            Ok(SymbolRecord {
                description: r.u32()?,
                private: r.bool()?,
            })
        })?;
        let bigints = read_arena(&mut r, |r| {
            let negative = r.bool()?;
            let len = r.count(8)?;
            let mut limbs = Vec::with_capacity(len);
            for _ in 0..len {
                limbs.push(r.u64()?);
            }
            Ok(BigIntRecord {
                negative,
                limbs: limbs.into(),
            })
        })?;
        let cells = read_arena(&mut r, |r| Ok(ValidityCell { valid: r.bool()? }))?;

        // 6. Payload arenas.
        let functions = read_arena(&mut r, |r| {
            Ok(FunctionRecord {
                scope: r.u32()?,
                bytecode: r.u32()?,
                native: r.u32()?,
                home_object: r.u32()?,
                fields: r.u32()?,
            })
        })?;
        let bytecode = read_arena(&mut r, |r| {
            Ok(FunctionBytecode {
                unit: r.u32()?,
                constants: Range {
                    start: r.u32()?,
                    len: r.u32()?,
                },
                constant_count: r.u32()?,
                children: Range {
                    start: r.u32()?,
                    len: r.u32()?,
                },
                child_count: r.u32()?,
            })
        })?;
        let internals = read_arena(&mut r, read_internal)?;

        // 7. CodeStore + DynamicUnits + fresh empty IcStore reserving each unit's sites.
        let mut ics = IcStore::default();
        let mut code_store = CodeStore::default();
        let static_count = r.count(16)?;
        for _ in 0..static_count {
            let mut unit = read_code_unit(&mut r)?;
            validate::validate(&unit, &|id| code_store.lookup(id))
                .map_err(|_| SnapshotError::Malformed)?;
            ics.reserve(&mut unit);
            code_store.push(unit);
        }
        let dyn_slot_count = r.count(1)?;
        let mut dyn_slots = Vec::with_capacity(dyn_slot_count);
        for _ in 0..dyn_slot_count {
            match r.u8()? {
                0 => dyn_slots.push(None),
                1 => {
                    let mut unit = read_code_unit(&mut r)?;
                    ics.reserve(&mut unit);
                    dyn_slots.push(Some(Rc::new(unit)));
                }
                _ => return Err(SnapshotError::Malformed),
            }
        }
        let dyn_code = DynamicUnits::from_snapshot(dyn_slots);

        // 8. RegExpStore.
        let re_count = r.count(1)?;
        let mut re_records = Vec::with_capacity(re_count);
        for _ in 0..re_count {
            match r.u8()? {
                0 => re_records.push(None),
                1 => {
                    let source = StringId(r.u32()?);
                    let flags = StringId(r.u32()?);
                    if !strings.is_live(source.0) || !strings.is_live(flags.0) {
                        return Err(SnapshotError::Malformed);
                    }
                    re_records.push(Some(RegExpRecord { source, flags }));
                }
                _ => return Err(SnapshotError::Malformed),
            }
        }
        let regexps = RegExpStore::from_snapshot(&strings, re_records)
            .map_err(|_| SnapshotError::Malformed)?;

        // 9. Prototypes.
        let proto_count = r.count(5)?;
        let mut prototypes = FxHashMap::default();
        prototypes.reserve(proto_count);
        for _ in 0..proto_count {
            let obj = ObjectId(r.u32()?);
            let cell = r.opt_u32()?.map(ValidityCellId);
            let dep_len = r.count(4)?;
            let mut dependents = Vec::with_capacity(dep_len);
            for _ in 0..dep_len {
                dependents.push(ObjectId(r.u32()?));
            }
            prototypes.insert(obj, PrototypeInfo { cell, dependents });
        }

        // 10. Heap metadata & roots.
        let fixed_len = r.count(8)?;
        let mut fixed = Vec::with_capacity(fixed_len);
        for _ in 0..fixed_len {
            fixed.push(Value::from_raw(r.u64()?));
        }
        let rej_len = r.count(8)?;
        let mut rejections = Vec::with_capacity(rej_len);
        for _ in 0..rej_len {
            rejections.push(Value::from_raw(r.u64()?));
        }
        let holey_len = r.count(4)?;
        let mut holey = FxHashSet::default();
        for _ in 0..holey_len {
            holey.insert(r.u32()?);
        }
        let mut closure_shapes = [None; CLOSURE_SHAPES];
        for slot in &mut closure_shapes {
            *slot = r.opt_u32()?.map(ShapeId);
        }
        let mut pending_closure_shapes = [None; CLOSURE_SHAPES];
        for slot in &mut pending_closure_shapes {
            *slot = r.opt_u32()?.map(ShapeId);
        }
        let mut arguments_shapes = [None; 2];
        for slot in &mut arguments_shapes {
            *slot = r.opt_u32()?.map(ShapeId);
        }
        let holes_writable = r.bool()?;
        let html_dda = r.bool()?;
        let global_generation = r.u32()?;
        let live_bytes = r.u64()? as usize;

        // 11. Realm.
        let global = ObjectId(r.u32()?);
        if !objects.is_live(global.0) {
            return Err(SnapshotError::Malformed);
        }
        let intr_count = r.count(4)?;
        if intr_count != Intrinsic::COUNT {
            return Err(SnapshotError::Malformed);
        }
        let mut intrinsics = [ObjectId(NONE); Intrinsic::COUNT];
        for slot in &mut intrinsics {
            let id = ObjectId(r.u32()?);
            if id.0 != NONE && !objects.is_live(id.0) {
                return Err(SnapshotError::Malformed);
            }
            *slot = id;
        }
        let lazy_installed = r.u32()?;
        let names_len = r.count(4)?;
        let mut names_vec = Vec::with_capacity(names_len);
        for _ in 0..names_len {
            let id = StringId(r.u32()?);
            if !strings.is_live(id.0) {
                return Err(SnapshotError::Malformed);
            }
            names_vec.push(id);
        }
        let names = Names::from_slice(&names_vec).ok_or(SnapshotError::Malformed)?;
        let sym_len = r.count(4)?;
        let mut sym_vec = Vec::with_capacity(sym_len);
        for _ in 0..sym_len {
            let id = SymbolId(r.u32()?);
            if !symbols.is_live(id.0) {
                return Err(SnapshotError::Malformed);
            }
            sym_vec.push(id);
        }
        let well_known = WellKnown::from_slice(&sym_vec).ok_or(SnapshotError::Malformed)?;
        let brand = SymbolId(r.u32()?);
        if !symbols.is_live(brand.0) {
            return Err(SnapshotError::Malformed);
        }
        let regexp_flags = match r.u8()? {
            0 => None,
            1 => {
                let shape = ShapeId(r.u32()?);
                let mut slots = [0u32; 8];
                for s in &mut slots {
                    *s = r.u32()?;
                }
                let mut getters = [ObjectId(NONE); 8];
                for g in &mut getters {
                    *g = ObjectId(r.u32()?);
                }
                let mut keys = [PropertyKey::from_raw(0); 8];
                for k in &mut keys {
                    *k = PropertyKey::from_raw(r.u32()?);
                }
                let exec_slot = r.u32()?;
                let exec = ObjectId(r.u32()?);
                let mut symbol_slots = [(SymbolId(0), 0u32); 5];
                for pair in &mut symbol_slots {
                    *pair = (SymbolId(r.u32()?), r.u32()?);
                }
                Some(RegExpFlagCache {
                    shape,
                    slots,
                    getters,
                    keys,
                    exec_slot,
                    exec,
                    symbol_slots,
                })
            }
            _ => return Err(SnapshotError::Malformed),
        };
        let regexp_instance_shape = match r.u8()? {
            0 => None,
            1 => Some((ShapeId(r.u32()?), r.u32()?)),
            _ => return Err(SnapshotError::Malformed),
        };

        // 12. Symbol registry.
        let reg_len = r.count(4)?;
        let mut symbol_registry = FxHashMap::default();
        for _ in 0..reg_len {
            let ulen = r.count(2)?;
            let mut units = Vec::with_capacity(ulen);
            for _ in 0..ulen {
                units.push(r.u16()?);
            }
            let sym = SymbolId(r.u32()?);
            if !symbols.is_live(sym.0) {
                return Err(SnapshotError::Malformed);
            }
            symbol_registry.insert(units, sym);
        }

        if !r.0.is_empty() {
            return Err(SnapshotError::Malformed);
        }

        let mut services = Services::default();
        let mut clock = crate::host::Monotonic::NONE;
        if let Some(mut host_hooks) = hooks {
            clock = host_hooks.monotonic();
            services.seed_random(host_hooks.random_seed());
            services.hooks = host_hooks;
        }
        services.symbol_registry = symbol_registry;

        let mut gc = GcState::new(options.heap);
        gc.clock = clock;
        gc.stats.live_bytes = live_bytes;
        gc.compact_fragmentation_pct = options.compact_fragmentation_pct;

        let vm = VmStack {
            limit: options.stack_limit,
            initial_registers: options.initial_registers,
            native_budget: options.native_stack_budget,
            native_depth: options.native_depth_limit,
            ..Default::default()
        };

        let mut heap = Heap {
            objects,
            shapes,
            strings,
            kept: Vec::new(),
            rejections,
            holey,
            modules: Vec::new(),
            rope_bytes: core::cell::Cell::new(0),
            ropes: FxHashMap::default(),
            html_dda,
            symbols,
            bigints,
            cells,
            values,
            payloads: PayloadArenas {
                functions,
                bytecode,
                internals,
            },
            atoms,
            atom_mode: AtomMode::Weak,
            pinned_atoms,
            held_atoms,
            code: dyn_code,
            regexps,
            shape_roots,
            last_root: None,
            prototypes,
            roots: Roots {
                stack: Default::default(),
                handles: Default::default(),
                fixed,
                linear: None,
            },
            gc,
            vm,
            ics,
            global_generation,
            buffer_epoch: 1,
            holes_writable,
            closure_shapes,
            pending_closure_shapes,
            arguments_shapes,
            jobs: VecDeque::new(),
            packed: Box::new(crate::heap::packed::PackedStore::default()),
            #[cfg(feature = "perceus-stats")]
            perceus_stats: crate::heap::report::PerceusStats::default(),
        };
        let reserved = heap.bytes();
        heap.gc
            .configure(options.min_heap, options.growth, reserved);
        heap.gc.compact_fragmentation_pct = options.compact_fragmentation_pct;
        heap.gc.stats.live_bytes = live_bytes;

        let realm = Realm::from_snapshot(
            global,
            intrinsics,
            lazy_installed,
            names,
            well_known,
            brand,
            regexp_flags,
            regexp_instance_shape,
        );

        Ok(Runtime {
            heap,
            code: code_store,
            realm,
            host: services,
        })
    }
}

#[cfg(all(test, feature = "snapshot-encode"))]
mod tests {
    use super::*;

    #[test]
    fn realm_snapshot_is_deterministic_and_round_trips() {
        let mut r1 = Runtime::new(RuntimeOptions::default()).unwrap();
        let snap1 = r1.snapshot(SnapshotOptions::default()).unwrap();
        let mut r2 = Runtime::new(RuntimeOptions::default()).unwrap();
        let snap2 = r2.snapshot(SnapshotOptions::default()).unwrap();
        assert_eq!(
            snap1, snap2,
            "two fresh realm snapshots must be byte-identical"
        );

        let mut loaded = Runtime::from_snapshot(&snap1, None, RuntimeOptions::default()).unwrap();
        loaded.run_gc();
        let report_orig = r1.memory_report();
        let report_loaded = loaded.memory_report();
        assert_eq!(report_orig.objects.live, report_loaded.objects.live);
        assert_eq!(report_orig.shapes.live, report_loaded.shapes.live);
        assert_eq!(report_orig.strings.live, report_loaded.strings.live);
        assert_eq!(report_orig.functions.live, report_loaded.functions.live);
    }

    #[test]
    fn truncated_or_flipped_snapshot_returns_err_without_panicking() {
        let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
        let snap = runtime.snapshot(SnapshotOptions::default()).unwrap();
        for len in 0..snap.len() {
            assert!(
                Runtime::from_snapshot(&snap[..len], None, RuntimeOptions::default()).is_err(),
                "truncation at {len} must fail"
            );
        }
        // Flip header, checksum, and payload bytes.
        for offset in [0, 4, 8, 12, 20, 24, snap.len() / 2, snap.len() - 1] {
            let mut bad = snap.clone();
            bad[offset] ^= 0xff;
            assert!(
                Runtime::from_snapshot(&bad, None, RuntimeOptions::default()).is_err(),
                "flip at {offset} must fail"
            );
        }
    }

    #[test]
    fn typed_array_snapshot_round_trips_and_rewarms_cache() {
        let mut r1 = Runtime::new(RuntimeOptions::default()).unwrap();
        let global = r1.global_object();
        let f32_ctor = r1.get_str(global, "Float32Array").unwrap();
        let view = r1
            .construct(f32_ctor, &[Value::int32(4)], f32_ctor)
            .unwrap();
        assert!(r1.set_str(global, "savedTa", view).unwrap());
        let view_obj = view.as_object().unwrap();
        assert!(r1.set_str(view_obj, "0", Value::number(1.5)).unwrap());
        assert!(r1.set_str(view_obj, "3", Value::number(4.25)).unwrap());

        let snap = r1.snapshot(SnapshotOptions::default()).unwrap();
        let mut loaded = Runtime::from_snapshot(&snap, None, RuntimeOptions::default()).unwrap();
        loaded.run_gc();

        let loaded_global = loaded.global_object();
        let loaded_ta = loaded
            .get_str(loaded_global, "savedTa")
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(loaded.get_str(loaded_ta, "0").unwrap(), Value::number(1.5));
        assert_eq!(loaded.get_str(loaded_ta, "3").unwrap(), Value::number(4.25));
        // Writing after snapshot restore must re-warm and persist cleanly.
        assert!(loaded.set_str(loaded_ta, "1", Value::number(-3.5)).unwrap());
        assert_eq!(loaded.get_str(loaded_ta, "1").unwrap(), Value::number(-3.5));
    }
}
