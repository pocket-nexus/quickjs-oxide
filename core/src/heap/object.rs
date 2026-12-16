//! Object headers and the kind-specific payload arenas.

use alloc::{boxed::Box, vec::Vec};
#[cfg(feature = "rom-realm")]
use core::cell::OnceCell;

use super::arena::{Arena, CowArena, Record};
#[cfg(feature = "rom-realm")]
use super::gc::Room;
#[cfg(feature = "rom-realm")]
use super::hash::FxHashMap;
use super::values::Range;
#[cfg(feature = "rom-realm")]
use crate::rom::RomInternal;
use crate::value::{ShapeId, Value};

/// Sentinel for an absent index in a `u32` payload field.
pub const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ObjectKind {
    Ordinary,
    Array,
    Function,
    /// A closure environment: `slots` holds the variables, `payload` the
    /// parent scope (or [`NONE`]).
    Scope,
    GlobalObject,
    /// An `arguments` object. Its elements hold the values of unmapped indices;
    /// a mapped one's `payload` is a scope object whose slot 0 is the mapped
    /// count and slots 1.. the parameters' cells, `Value::EMPTY` once an index
    /// is unmapped. An unmapped one's payload is [`NONE`].
    Arguments,
    /// A regular expression: `payload` indexes the runtime's program store;
    /// `lastIndex` is an own data property.
    RegExp,
    /// A `for-in` enumeration, never exposed to JavaScript: the elements are
    /// the key snapshot, slot 0 the object, slot 1 the key count, `payload` the
    /// cursor.
    ForInIterator,
    /// A plain kind no builtin allocates: a host function is a
    /// [`ObjectKind::Function`] with a `native` index.
    Native,
    /// `new String(s)`: internal slot 0 the string. Its indices are exotic;
    /// `length` is an own data property.
    StringWrapper,
    /// `new Number(n)`: internal slot 0 the number.
    NumberWrapper,
    /// `new Boolean(b)`: internal slot 0 the boolean.
    BooleanWrapper,
    /// `Object(symbol)`: internal slot 0 the symbol.
    SymbolWrapper,
    /// `Object(bigint)`: internal slot 0 the BigInt.
    BigIntWrapper,
    /// A `Date`: internal slot 0 the time value.
    Date,
    /// A bound function: internal slots the target, the bound `this`, then
    /// the bound arguments.
    BoundFunction,
    /// A proxy: internal slot 0 the target, slot 1 the handler (`null` once
    /// revoked).
    Proxy,
    /// A typed array: internal slot 0 the buffer, the data its view. Canonical
    /// numeric keys are its elements, never properties.
    TypedArray,
    /// A module namespace: internal slot 0 the module, then per export (the
    /// data's sorted keys) its cell or, for a namespace export, its module.
    ModuleNamespace,
    /// An object whose internal slots hold builtin state the natives read:
    /// iterators, promises, collections and the like. `Internal::tag` says
    /// which.
    Builtin,
    /// Poison written over a freed header.
    Free,
}

impl ObjectKind {
    /// Kinds whose `payload` indexes an [`Internal`] record.
    #[inline]
    pub const fn has_internal(self) -> bool {
        matches!(
            self,
            ObjectKind::StringWrapper
                | ObjectKind::NumberWrapper
                | ObjectKind::BooleanWrapper
                | ObjectKind::SymbolWrapper
                | ObjectKind::BigIntWrapper
                | ObjectKind::Date
                | ObjectKind::BoundFunction
                | ObjectKind::Proxy
                | ObjectKind::TypedArray
                | ObjectKind::ModuleNamespace
                | ObjectKind::Builtin
        )
    }

    /// Kinds whose index properties may live in the element range.
    #[inline]
    pub const fn has_elements(self) -> bool {
        matches!(
            self,
            ObjectKind::Ordinary
                | ObjectKind::Array
                | ObjectKind::Function
                | ObjectKind::Arguments
                | ObjectKind::RegExp
                | ObjectKind::NumberWrapper
                | ObjectKind::BooleanWrapper
                | ObjectKind::SymbolWrapper
                | ObjectKind::BigIntWrapper
                | ObjectKind::Date
                | ObjectKind::BoundFunction
                | ObjectKind::Builtin
                | ObjectKind::GlobalObject
        )
    }

    /// Kinds whose internal methods are not the ordinary ones for every key:
    /// property lookups that meet one leave the heap-only fast paths for
    /// `vm::property`'s dispatch.
    #[inline]
    pub const fn is_exotic(self) -> bool {
        matches!(
            self,
            ObjectKind::StringWrapper
                | ObjectKind::Proxy
                | ObjectKind::TypedArray
                | ObjectKind::ModuleNamespace
        )
    }
}

pub mod flags {
    pub const EXTENSIBLE: u8 = 1 << 0;
    pub const USED_AS_PROTOTYPE: u8 = 1 << 1;
    pub const CALLABLE: u8 = 1 << 2;
    pub const CONSTRUCTOR: u8 = 1 << 3;
    pub const DICTIONARY: u8 = 1 << 4;
    /// An error object (`new_error` sets it), so `Object.prototype.toString`
    /// and the error checks need no prototype walk.
    pub const ERROR: u8 = 1 << 5;
    /// Index properties live as named properties only: the element range is
    /// empty and stays so. Set when an element gets attributes other than
    /// writable, enumerable, configurable, or the object stops being
    /// extensible.
    pub const SPARSE: u8 = 1 << 6;
    /// An array whose `length` is not writable.
    pub const LENGTH_READONLY: u8 = 1 << 7;
}

/// One fixed-size record per object (20 bytes).
#[derive(Clone, Copy, Debug)]
pub struct ObjectHeader {
    pub shape: ShapeId,
    pub slots_start: u32,
    pub elements_start: u32,
    /// Index into the kind's side arena, or an inline payload: the array
    /// length, the parent scope.
    pub payload: u32,
    pub slots_log: u8,
    pub elements_log: u8,
    pub kind: ObjectKind,
    pub flags: u8,
}

const _: () = assert!(size_of::<ObjectHeader>() <= 24);

impl ObjectHeader {
    pub fn new(
        kind: ObjectKind,
        shape: ShapeId,
        slots: Range,
        elements: Range,
        payload: u32,
        flags: u8,
    ) -> Self {
        ObjectHeader {
            shape,
            slots_start: slots.start,
            elements_start: elements.start,
            payload,
            slots_log: slots.exponent(),
            elements_log: elements.log(),
            kind,
            flags,
        }
    }

    /// The named property slots: always a power of two
    /// ([`ValueHeap::alloc_slots`](super::values::ValueHeap::alloc_slots)).
    #[inline]
    pub fn slots(&self) -> Range {
        Range::from_exponent(self.slots_start, self.slots_log)
    }

    #[inline]
    pub fn set_slots(&mut self, range: Range) {
        debug_assert!(range.len == 0 || range.len.is_power_of_two());
        self.slots_start = range.start;
        self.slots_log = range.exponent();
    }

    #[inline]
    pub fn elements(&self) -> Range {
        Range::from_log(self.elements_start, self.elements_log)
    }

    #[inline]
    pub fn set_elements(&mut self, range: Range) {
        self.elements_start = range.start;
        self.elements_log = range.log();
    }

    #[inline]
    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
}

impl Record for ObjectHeader {
    fn vacant() -> Self {
        ObjectHeader::new(
            ObjectKind::Free,
            ShapeId(NONE),
            Range::EMPTY,
            Range::EMPTY,
            NONE,
            0,
        )
    }
}

/// The payload of a `Function` object.
#[derive(Clone, Copy, Debug)]
pub struct FunctionRecord {
    /// The captured scope object, or [`NONE`].
    pub scope: u32,
    /// A [`FunctionBytecode`] index, or [`NONE`].
    pub bytecode: u32,
    /// A [`Native`](crate::vm::native::Native) index for a host function, or
    /// [`NONE`].
    pub native: u32,
    /// The home object of a method that uses `super`, or [`NONE`].
    pub home_object: u32,
    /// A class constructor's instance-field initializer function, or
    /// [`NONE`].
    pub fields: u32,
}

impl Record for FunctionRecord {
    fn vacant() -> Self {
        FunctionRecord {
            scope: NONE,
            bytecode: NONE,
            native: NONE,
            home_object: NONE,
            fields: NONE,
        }
    }
}

/// The heap side of one published code unit, shared by every closure over
/// it: the constant table, and the records of the unit's children (as
/// `Int32` record indices) so that a live function keeps every function it
/// can create alive. Both are value-heap ranges, traced like everything else.
#[derive(Clone, Copy, Debug)]
pub struct FunctionBytecode {
    /// The [`CodeUnitId`](crate::bytecode::CodeUnitId) index.
    pub unit: u32,
    pub constants: Range,
    pub constant_count: u32,
    pub children: Range,
    pub child_count: u32,
}

impl Record for FunctionBytecode {
    fn vacant() -> Self {
        FunctionBytecode {
            unit: NONE,
            constants: Range::EMPTY,
            constant_count: 0,
            children: Range::EMPTY,
            child_count: 0,
        }
    }
}

/// The internal state of an object of a kind with [`ObjectKind::has_internal`]:
/// internal slots, traced like properties, and data that holds no values.
#[derive(Debug)]
pub struct Internal {
    /// What the slots mean, for [`ObjectKind::Builtin`] objects.
    pub tag: InternalTag,
    pub slots: Vec<Value>,
    pub data: InternalData,
}

/// Which builtin an [`ObjectKind::Builtin`] object belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InternalTag {
    None,
    ArrayIterator,
    StringIterator,
    MapIterator,
    SetIterator,
    RegExpStringIterator,
    IteratorHelper,
    WrapForValidIterator,
    AsyncFromSyncIterator,
    Promise,
    /// A `then` record: the capability's promise, resolve and reject, the two
    /// handlers, and the async frame an `await` resumes.
    PromiseReaction,
    Map,
    Set,
    WeakMap,
    WeakSet,
    WeakRef,
    FinalizationRegistry,
    Generator,
    AsyncGenerator,
    AsyncFunction,
    ArrayBuffer,
    SharedArrayBuffer,
    TypedArray,
    DataView,
    ModuleNamespace,
    /// A closure environment for a native function (`FunctionRecord::scope`
    /// of a native): its slots are the native's captured values.
    NativeData,
    /// Test262's `$262.IsHTMLDDA`: falsy, `typeof` "undefined", loosely equal
    /// to `null` and `undefined`, and callable (returning `null`).
    HtmlDda,
    /// A `JSON.rawJSON` object (its brand).
    RawJson,
    /// A module record.
    Module,
    /// An object the `Iterator` constructor made for a subclass: QuickJS's
    /// `JS_CLASS_ITERATOR`, which its printer names.
    Iterator,
    /// An embedder's host object: its datum is `InternalData::HostData`.
    HostData,
}

/// Non-value state of an internal record.
#[derive(Debug, Default)]
pub enum InternalData {
    #[default]
    None,
    Bytes(Vec<u8>),
    /// A suspended generator or async frame; its registers are the record's
    /// slots from [`FRAME_SLOTS`].
    Frame(SavedFrame),
    /// A collection's index; its entries are the record's slots.
    Table(Box<super::table::Table>),
    /// A collection iterator's position, moved by compactions.
    Cursor(alloc::rc::Rc<core::cell::Cell<u32>>),
    /// An `ArrayBuffer` or `SharedArrayBuffer`.
    Buffer(Box<super::buffer::Buffer>),
    /// A typed array's or `DataView`'s window; slot 0 is the buffer.
    View(super::buffer::View),
    /// A module record's state.
    Module(Box<crate::vm::module::ModuleData>),
    /// A module namespace's export names, sorted.
    Exports(Box<[super::atom::PropertyKey]>),
    /// A host function's body (`InternalTag::NativeData` of a host
    /// closure); the record's slots are the values it captured.
    HostFn(crate::vm::native::HostBody),
    /// An embedder's value attached to a host object
    /// (`InternalTag::HostData`).
    HostData(alloc::rc::Rc<dyn core::any::Any>),
}

/// The internal slots of a suspended activation before its registers: the
/// function, then the kind's own (an async function's promise, an async
/// generator's request queue).
pub const FRAME_SLOTS: usize = 2;

/// The header of a suspended frame: everything `Frame` holds that is not a
/// heap reference (the function is internal slot 0) or a position in the
/// register file.
#[derive(Clone, Copy, Debug)]
pub struct SavedFrame {
    pub unit: u32,
    pub bytecode: u32,
    /// Where it resumes: the instruction after its suspension point.
    pub pc: u32,
    pub argc: u32,
    /// The activation's state (`vm::suspend`'s constants).
    pub state: u8,
}

impl Record for Internal {
    fn vacant() -> Self {
        Internal {
            tag: InternalTag::None,
            slots: Vec::new(),
            data: InternalData::None,
        }
    }
}

impl Internal {
    /// Bytes owned outside the arena: charged to the trigger by the
    /// allocating calls that grow them, not tracked by the arena (the slots
    /// change size after allocation).
    pub fn owned_bytes(&self) -> usize {
        self.slots.capacity() * size_of::<Value>()
            + match &self.data {
                InternalData::None
                | InternalData::Frame(_)
                | InternalData::Cursor(_)
                | InternalData::View(_)
                | InternalData::Module(_)
                | InternalData::HostFn(_)
                | InternalData::HostData(_) => 0,
                InternalData::Exports(keys) => keys.len() * 8,
                InternalData::Buffer(buffer) => buffer.owned_bytes(),
                InternalData::Bytes(bytes) => bytes.capacity(),
                InternalData::Table(table) => table.owned_bytes(),
            }
    }
}

/// A borrowed view of an [`Internal`] record (in Flash ROM or dynamic RAM)
/// that never triggers Copy-on-Write or allocation.
#[derive(Clone, Copy, Debug)]
pub struct InternalRef<'a> {
    pub tag: InternalTag,
    pub slots: &'a [Value],
    pub data: &'a InternalData,
}

#[cfg(not(feature = "rom-realm"))]
pub type InternalArena = Arena<Internal>;

#[cfg(not(feature = "rom-realm"))]
impl Arena<Internal> {
    #[inline]
    pub fn tag_of(&self, index: u32) -> InternalTag {
        self.get(index).tag
    }

    #[inline]
    pub fn slot_of(&self, index: u32, slot: usize) -> Value {
        self.get(index).slots[slot]
    }

    #[inline]
    pub fn view(&self, index: u32) -> InternalRef<'_> {
        let record = self.get(index);
        InternalRef {
            tag: record.tag,
            slots: &record.slots,
            data: &record.data,
        }
    }

    #[inline]
    pub fn push_slot_growth_bytes(&self, index: u32) -> usize {
        let record = self.get(index);
        if record.slots.len() == record.slots.capacity() {
            record.slots.capacity().max(4) * 8
        } else {
            0
        }
    }
}

/// Split ROM + RAM internal-payload arena with lazy Copy-on-Write.
#[cfg(feature = "rom-realm")]
pub struct InternalArena {
    rom: &'static [RomInternal],
    rom_slots: &'static [Value],
    cow: FxHashMap<u32, Internal>,
    /// Lazily allocated GC reachability bitmap for ROM indices (GC scratch;
    /// not counted in dynamic heap bytes).
    rom_marks: Vec<u64>,
    /// Lazily materialized `&Internal` cache for legacy `get()` callers on
    /// unmodified ROM records. Never touched by internal engine code.
    rom_cache: OnceCell<Box<[OnceCell<Internal>]>>,
    /// Reusable `InternalData::None` value for zero-allocation `InternalRef`.
    empty_data: InternalData,
    ram: Arena<Internal>,
}

#[cfg(feature = "rom-realm")]
impl Default for InternalArena {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "rom-realm")]
impl InternalArena {
    pub fn new() -> Self {
        InternalArena {
            rom: &[],
            rom_slots: &[],
            cow: FxHashMap::default(),
            rom_marks: Vec::new(),
            rom_cache: OnceCell::new(),
            empty_data: InternalData::None,
            ram: Arena::new(),
        }
    }

    pub fn from_rom(rom: &'static [RomInternal], rom_slots: &'static [Value]) -> Self {
        let base = u32::try_from(rom.len()).expect("ROM internal arena overflow");
        InternalArena {
            rom,
            rom_slots,
            cow: FxHashMap::default(),
            rom_marks: Vec::new(),
            rom_cache: OnceCell::new(),
            empty_data: InternalData::None,
            ram: Arena::with_base(base),
        }
    }

    #[inline(always)]
    pub fn rom_len(&self) -> usize {
        self.rom.len()
    }

    #[inline(always)]
    pub fn is_rom(&self, index: u32) -> bool {
        (index as usize) < self.rom.len()
    }

    #[inline]
    pub fn tag_of(&self, index: u32) -> InternalTag {
        if (index as usize) < self.rom.len() {
            if let Some(record) = self.cow.get(&index) {
                record.tag
            } else {
                self.rom[index as usize].tag
            }
        } else {
            self.ram.get(index).tag
        }
    }

    #[inline]
    pub fn slot_of(&self, index: u32, slot: usize) -> Value {
        if (index as usize) < self.rom.len() {
            if let Some(record) = self.cow.get(&index) {
                record.slots[slot]
            } else {
                let r = self.rom[index as usize];
                self.rom_slots[r.slots_start as usize + slot]
            }
        } else {
            self.ram.get(index).slots[slot]
        }
    }

    /// Zero-allocation borrowed view of `index` (from Flash ROM, CoW overlay,
    /// or dynamic RAM).
    #[inline]
    pub fn view(&self, index: u32) -> InternalRef<'_> {
        if (index as usize) < self.rom.len() {
            if let Some(record) = self.cow.get(&index) {
                InternalRef {
                    tag: record.tag,
                    slots: &record.slots,
                    data: &record.data,
                }
            } else {
                let r = self.rom[index as usize];
                let start = r.slots_start as usize;
                InternalRef {
                    tag: r.tag,
                    slots: &self.rom_slots[start..start + r.slots_len as usize],
                    data: &self.empty_data,
                }
            }
        } else {
            let record = self.ram.get(index);
            InternalRef {
                tag: record.tag,
                slots: &record.slots,
                data: &record.data,
            }
        }
    }

    #[inline]
    #[track_caller]
    pub fn get(&self, index: u32) -> &Internal {
        if (index as usize) < self.rom.len() {
            if let Some(record) = self.cow.get(&index) {
                return record;
            }
            self.rom_materialized(index)
        } else {
            self.ram.get(index)
        }
    }

    #[cold]
    #[inline(never)]
    fn rom_materialized(&self, index: u32) -> &Internal {
        let slots = self.rom_cache.get_or_init(|| {
            (0..self.rom.len())
                .map(|_| OnceCell::new())
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        slots[index as usize].get_or_init(|| {
            let r = self.rom[index as usize];
            let start = r.slots_start as usize;
            Internal {
                tag: r.tag,
                slots: self.rom_slots[start..start + r.slots_len as usize].to_vec(),
                data: InternalData::None,
            }
        })
    }

    /// Bytes the CoW overlay and slot vector would grow by if one slot is
    /// pushed onto `index`.
    #[inline]
    pub fn push_slot_growth_bytes(&self, index: u32) -> usize {
        if (index as usize) < self.rom.len() {
            if let Some(record) = self.cow.get(&index) {
                if record.slots.len() == record.slots.capacity() {
                    record.slots.capacity().max(4) * 8
                } else {
                    0
                }
            } else {
                let r = self.rom[index as usize];
                let new_cap = (r.slots_len as usize + 1).next_power_of_two().max(4);
                super::hash::map_insert_growth_bytes(&self.cow) + new_cap * 8
            }
        } else {
            let record = self.ram.get(index);
            if record.slots.len() == record.slots.capacity() {
                record.slots.capacity().max(4) * 8
            } else {
                0
            }
        }
    }

    #[inline]
    #[track_caller]
    pub fn get_mut(&mut self, index: u32) -> &mut Internal {
        if (index as usize) < self.rom.len() {
            self.cow_mut(index)
        } else {
            self.ram.get_mut(index)
        }
    }

    #[cold]
    #[inline(never)]
    fn cow_mut(&mut self, index: u32) -> &mut Internal {
        self.cow.entry(index).or_insert_with(|| {
            let r = self.rom[index as usize];
            let start = r.slots_start as usize;
            let slots = self.rom_slots[start..start + r.slots_len as usize].to_vec();
            Internal {
                tag: r.tag,
                slots,
                data: InternalData::None,
            }
        })
    }

    #[inline(always)]
    pub fn alloc(&mut self, value: Internal, room: &mut Room) -> u32 {
        self.ram.alloc(value, room)
    }

    pub fn growth_bytes(&self, count: usize) -> usize {
        self.ram.growth_bytes(count)
    }

    #[inline]
    pub fn is_live(&self, index: u32) -> bool {
        if self.is_rom(index) {
            true
        } else {
            self.ram.is_live(index)
        }
    }

    pub fn live_count(&self) -> usize {
        self.rom.len() + self.ram.live_count()
    }

    pub fn ram_live_count(&self) -> usize {
        self.ram.live_count()
    }

    pub fn slot_count(&self) -> usize {
        self.rom.len() + self.ram.slot_count()
    }

    pub fn ram_slot_count(&self) -> usize {
        self.ram.slot_count()
    }

    pub fn cow_count(&self) -> usize {
        self.cow.len()
    }

    pub fn cow_iter(&self) -> impl Iterator<Item = (u32, &Internal)> + '_ {
        self.cow.iter().map(|(&index, record)| (index, record))
    }

    fn cow_bytes(&self) -> usize {
        self.cow.capacity() * (size_of::<(u32, Internal)>() + 1)
            + self.cow.values().map(Internal::owned_bytes).sum::<usize>()
    }

    pub fn bytes(&self) -> usize {
        self.ram.bytes() + self.cow_bytes()
    }

    pub fn used_bytes(&self) -> usize {
        self.ram.used_bytes()
            + self.cow.len() * size_of::<Internal>()
            + self.cow.values().map(Internal::owned_bytes).sum::<usize>()
    }

    #[inline]
    #[track_caller]
    pub fn mark(&mut self, index: u32) -> bool {
        if self.is_rom(index) {
            if self.rom_marks.is_empty() {
                self.rom_marks.resize(self.rom.len().div_ceil(64), 0);
            }
            let word = (index >> 6) as usize;
            let mask = 1u64 << (index & 63);
            let fresh = self.rom_marks[word] & mask == 0;
            self.rom_marks[word] |= mask;
            fresh
        } else {
            self.ram.mark(index)
        }
    }

    #[inline]
    pub fn is_marked(&self, index: u32) -> bool {
        if self.is_rom(index) {
            if self.rom_marks.is_empty() {
                return false;
            }
            let word = (index >> 6) as usize;
            let mask = 1u64 << (index & 63);
            self.rom_marks[word] & mask != 0
        } else {
            self.ram.is_marked(index)
        }
    }

    pub fn clear_marks(&mut self) {
        self.ram.clear_marks();
        self.rom_marks.fill(0);
    }

    pub fn sweep(&mut self, mut dead: impl FnMut(u32, Internal)) -> usize {
        let mut freed = self.ram.sweep(&mut dead);
        if !self.cow.is_empty() {
            let dead_rom: Vec<u32> = self
                .cow
                .keys()
                .copied()
                .filter(|&index| !self.is_marked(index))
                .collect();
            for index in dead_rom {
                if let Some(record) = self.cow.remove(&index) {
                    dead(index, record);
                    freed += 1;
                }
            }
            if self.cow.is_empty() {
                self.cow.shrink_to_fit();
            }
        }
        freed
    }

    pub fn live_indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.ram.live_indices()
    }

    pub fn free_indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.ram.free_indices()
    }

    pub fn free_count_matches(&self) -> bool {
        self.ram.free_count_matches()
    }

    pub fn marks_equal_live(&self) -> Option<u32> {
        self.ram.marks_equal_live()
    }
}

#[derive(Default)]
pub struct PayloadArenas {
    pub functions: CowArena<FunctionRecord>,
    pub bytecode: Arena<FunctionBytecode>,
    pub internals: InternalArena,
}
