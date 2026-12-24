//! Register bytecode: fixed-width instructions, code units and the store that
//! owns them.
//!
//! A code unit is built once by the lowering, checked once by
//! [`validate`](validate::validate) when it is published, and then run
//! without any decoding: the main loop matches on the typed [`Opcode`] and
//! indexes registers with plain `[]`. Units published before the program
//! runs live in the [`CodeStore`] for the runtime's lifetime; units compiled
//! at run time live in the heap, which frees each once no function, frame
//! or job reaches it.

pub mod builder;
pub(crate) mod call_plan;
pub mod disasm;
pub mod image;
pub mod opcode;
pub mod source;
#[cfg(feature = "static-code")]
mod static_code;
pub mod validate;

use alloc::{boxed::Box, vec, vec::Vec};
use core::fmt;

pub use self::builder::CodeBuilder;
pub use self::disasm::disassemble;
pub use self::opcode::{Format, Opcode};
pub use self::source::{FunctionSource, SHARED_SOURCE_OVERHEAD, SharedSource};
#[cfg(feature = "static-code")]
pub use self::static_code::Instructions;
pub use self::validate::{ValidateError, ValidateErrorKind};
use crate::heap::atom::PropertyKey;

/// Owned instruction storage. With `static-code`, the same field also
/// accepts read-only instruction slices.
#[cfg(not(feature = "static-code"))]
pub type Instructions = Box<[Insn]>;

/// One register instruction. `a`, `b`, `c` are register operands or small
/// counts; `imm` is a constant index, an absolute jump target, a key's bits,
/// a scope slot or an `i32` literal, as the opcode's [`Format`] says.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub op: Opcode,
    pub a: u8,
    pub b: u8,
    pub c: u8,
    pub imm: u32,
}

const _: () = assert!(size_of::<Insn>() == 8);

/// Register operands address a 256-register window; registers above it are
/// reached through `LoadWide` and `StoreWide`.
pub const WINDOW: u32 = 256;

impl Insn {
    #[inline]
    pub const fn new(op: Opcode, a: u8, b: u8, c: u8, imm: u32) -> Insn {
        Insn { op, a, b, c, imm }
    }

    /// The `imm` field read as an `i32` literal.
    #[inline]
    pub const fn int(self) -> i32 {
        self.imm as i32
    }

    /// The `i16` literal of an [`Format::AShortJump`] instruction.
    #[inline]
    pub const fn short(self) -> i16 {
        (self.b as u16 | (self.c as u16) << 8) as i16
    }

    /// Whether `imm` names a property key.
    #[inline]
    pub const fn has_key(self) -> bool {
        matches!(self.op.format(), Format::Key | Format::AKey | Format::ABKey)
    }

    /// The `imm` field read as a property key.
    #[inline]
    pub const fn key(self) -> PropertyKey {
        PropertyKey::from_raw(self.imm)
    }

    /// The cache site of an instruction that has one: `c` for `GetField` and
    /// `SetField`, `b | c << 8` for the global forms, `imm` for `New`. An index
    /// into the unit's entries of the [`IcStore`](crate::vm::ic::IcStore).
    #[inline]
    pub const fn site(self) -> Option<u32> {
        match self.op {
            Opcode::GetField | Opcode::SetField | Opcode::NewObjectLit => Some(self.c as u32),
            Opcode::GetGlobal | Opcode::GetGlobalOrUndefined | Opcode::SetGlobal => {
                Some(self.b as u32 | (self.c as u32) << 8)
            }
            Opcode::New => Some(self.imm),
            _ => None,
        }
    }

    /// Whether `imm` is a jump target.
    #[inline]
    pub const fn has_target(self) -> bool {
        matches!(
            self.op.format(),
            Format::Jump | Format::AJump | Format::ABJump | Format::AShortJump
        )
    }
}

impl fmt::Debug for Insn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} a={} b={} c={} imm={:#x}",
            self.op.name(),
            self.a,
            self.b,
            self.c,
            self.imm
        )
    }
}

/// Index of a [`CodeUnit`] in the [`CodeStore`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CodeUnitId(pub(crate) u32);

impl CodeUnitId {
    #[inline]
    pub const fn index(self) -> u32 {
        self.0
    }
}

impl fmt::Debug for CodeUnitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CodeUnitId({})", self.0)
    }
}

/// An exception handler: a throw at an instruction in `start..end` stores the
/// thrown value in `register` (the temporary at the handler's stack depth)
/// and continues at `target`. Entries are ordered innermost first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handler {
    pub start: u32,
    pub end: u32,
    pub target: u32,
    pub register: u16,
}

pub mod flags {
    /// Strict-mode code: `this` is not coerced.
    pub const STRICT: u16 = 1 << 0;
    /// The function may be called with `new`.
    pub const CONSTRUCTOR: u16 = 1 << 1;
    /// An arrow function: `this` is lexical, never a constructor.
    pub const ARROW: u16 = 1 << 2;
    /// A script body.
    pub const SCRIPT: u16 = 1 << 3;
    /// The function reads its actual arguments past its parameters
    /// (`arguments` or a rest parameter): entering it keeps the extra
    /// arguments above its registers.
    pub const ARGUMENTS: u16 = 1 << 4;
    /// The function reads `new.target`: its first local, right after the
    /// parameters, receives it when it is entered by a construction.
    pub const NEW_TARGET: u16 = 1 << 5;
    /// A class constructor: calling it without `new` throws.
    pub const CLASS_CONSTRUCTOR: u16 = 1 << 6;
    /// A derived class constructor: no receiver is created; `this` is bound
    /// by `super()`.
    pub const DERIVED: u16 = 1 << 7;
    /// A generator function.
    pub const GENERATOR: u16 = 1 << 8;
    /// An async function (with `GENERATOR`, an async generator).
    pub const ASYNC: u16 = 1 << 9;
    /// `MakeClosure` gives the function a `prototype` object (an ordinary
    /// function or a generator; class constructors get theirs from
    /// `MakeClass`).
    pub const PROTOTYPE: u16 = 1 << 10;
    /// Module code.
    pub const MODULE: u16 = 1 << 11;
    /// A class field or static initializer that brands its receiver with its
    /// home object's private-method brand before it runs.
    pub const BRAND: u16 = 1 << 12;
    /// The root of `eval` code: `import()` in it resolves against the code
    /// that called `eval`.
    pub const EVAL: u16 = 1 << 13;
}

/// Where a closure created by `MakeClosure` gets one captured cell, read in
/// the frame that runs the `MakeClosure`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    /// A slot with no cell (a global the closure reads by name).
    None,
    /// The cell in this register of the creating frame.
    Register(u16),
    /// The creating function's own capture at this index.
    Outer(u16),
    /// The cell in this slot of the creating frame's spill scope (a local
    /// past the register window).
    Slot(u16),
}

/// [`CodeUnit::spill_register`] of a unit without a spill scope.
pub const NO_SPILL: u16 = u16::MAX;

/// Tables needed by the exception paths, diagnostics and dynamic code.
/// A stripped function can keep its name without allocating any of these.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitMetadata {
    pub handlers: Box<[Handler]>,
    /// The script or module the function belongs to, for `import()`.
    pub filename: Option<alloc::rc::Rc<str>>,
    /// Where the instructions came from, sorted by `pc`: each entry holds
    /// for its instruction and the ones after it up to the next. Empty when
    /// the producer recorded none.
    pub positions: Box<[SourcePosition]>,
    /// The one-based line and column of the function's definition, for
    /// `Function.prototype.lineNumber` and `columnNumber`.
    pub definition: Option<(u32, u32)>,
    /// The function's source text, for `Function.prototype.toString`, in
    /// WTF-8 (a lone surrogate of `Function` constructor source is kept as
    /// its three-byte form, as QuickJS's `JS_ToCStringLen2` keeps it).
    pub source: Option<FunctionSource>,
    /// Sorted indices of the calls written as a direct `eval`, which runs as
    /// indirect eval: a backtrace lists no native frame for them, as QuickJS's
    /// direct eval has none.
    pub direct_eval_sites: Box<[u32]>,
    /// The atoms a dynamic unit keeps alive ([`CodeUnit::key_atoms`]), set
    /// when it is published; empty for a static unit, whose atoms are
    /// pinned.
    pub atoms: Box<[crate::value::StringId]>,
}

/// A one-based source line and column, from instruction `pc` on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourcePosition {
    pub pc: u32,
    pub line: u32,
    pub column: u32,
}

impl UnitMetadata {
    fn into_optional(self) -> Option<Box<Self>> {
        (!self.handlers.is_empty()
            || self.filename.is_some()
            || !self.positions.is_empty()
            || self.definition.is_some()
            || self.source.is_some()
            || !self.direct_eval_sites.is_empty()
            || !self.atoms.is_empty())
        .then(|| Box::new(self))
    }

    fn bytes(&self) -> usize {
        size_of::<Self>()
            + core::mem::size_of_val(&*self.handlers)
            + core::mem::size_of_val(&*self.positions)
            + self.source.as_ref().map_or(0, FunctionSource::owned_bytes)
            + core::mem::size_of_val(&*self.direct_eval_sites)
            + core::mem::size_of_val(&*self.atoms)
    }
}

/// The compiled form of one function.
///
/// The register window of a frame is laid out as: register 0 is `this`, then
/// `parameter_count` parameters, then `local_count` locals, then the operand
/// temporaries up to `register_count`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeUnit {
    /// Storage operands. Use [`Self::instruction`] for resolved keys.
    pub code: Instructions,
    pub register_count: u16,
    pub parameter_count: u16,
    pub local_count: u16,
    pub flags: u16,
    /// Distinct `this.x =` names in a constructor body: the slots `New`
    /// reserves on the receiver.
    pub this_slots: u16,
    /// The length of the constant table attached on the heap.
    pub constant_count: u32,
    /// The register holding the frame's spill scope, or [`NO_SPILL`]: a
    /// function with more locals than the register window holds keeps the
    /// rest in the slots of one scope object, created by `NewSpill`.
    pub spill_register: u16,
    /// The slots of the spill scope.
    pub spill_slots: u16,
    /// A published unit can be borrowed across heap calls. Only the cache
    /// allocator changes this offset, once, after reserving the full range.
    pub(crate) ic_base: core::cell::Cell<u32>,
    /// Cache sites, numbered by [`CodeBuilder::finish`](builder::CodeBuilder::finish).
    pub ic_count: u32,
    /// Inner functions, by `MakeClosure` index. Published before the unit.
    pub children: Box<[CodeUnitId]>,
    /// The cells a closure over this unit captures, from the frame that
    /// creates it; `LoadCaptured` indexes them.
    pub captures: Box<[Capture]>,
    /// The name for diagnostics, also present in stripped images. It can
    /// differ from the inferred name of the function object.
    pub debug_name: Box<str>,
    /// The function's `name` (an atom), or `None` for `""`.
    pub name_atom: Option<crate::value::StringId>,
    /// The function's `length`.
    pub length: u16,
    /// Absent for a stripped static unit with no handlers or direct eval.
    metadata: Option<Box<UnitMetadata>>,
}

impl CodeUnit {
    /// Access the optional tables without creating them.
    pub fn metadata(&self) -> Option<&UnitMetadata> {
        self.metadata.as_deref()
    }

    /// Create the tables when editing an unpublished unit.
    pub fn metadata_mut(&mut self) -> &mut UnitMetadata {
        self.metadata.get_or_insert_default()
    }

    pub fn handlers(&self) -> &[Handler] {
        self.metadata().map_or(&[], |m| &m.handlers)
    }

    pub fn positions(&self) -> &[SourcePosition] {
        self.metadata().map_or(&[], |m| &m.positions)
    }

    /// The line and column of the last position at or before `pc`.
    pub fn position(&self, pc: u32) -> Option<(u32, u32)> {
        let positions = self.positions();
        let after = positions.partition_point(|entry| entry.pc <= pc);
        let entry = positions[..after].last()?;
        Some((entry.line, entry.column))
    }

    pub fn filename(&self) -> Option<&str> {
        self.metadata()?.filename.as_deref()
    }

    pub fn definition(&self) -> Option<(u32, u32)> {
        self.metadata()?.definition
    }

    pub fn source(&self) -> Option<&[u8]> {
        self.metadata()?.source.as_deref()
    }

    pub fn source_entry(&self) -> Option<&FunctionSource> {
        self.metadata()?.source.as_ref()
    }

    pub fn shared_source(&self) -> Option<&SharedSource> {
        self.source_entry()?.shared_source()
    }

    pub fn direct_eval_sites(&self) -> &[u32] {
        self.metadata().map_or(&[], |m| &m.direct_eval_sites)
    }

    pub fn atoms(&self) -> &[crate::value::StringId] {
        self.metadata().map_or(&[], |m| &m.atoms)
    }

    /// First entry in this runtime's inline-cache store, or `None` while
    /// an image function's cache range is deferred.
    #[inline]
    pub fn ic_base(&self) -> Option<u32> {
        let base = self.ic_base.get();
        (base != u32::MAX).then_some(base)
    }

    /// Every frame has a cache range before it starts executing. Resuming
    /// a frame keeps that range, even after a collection.
    #[inline(always)]
    pub(crate) fn active_ic_base(&self) -> usize {
        debug_assert!(self.ic_base().is_some());
        self.ic_base.get() as usize
    }

    /// The instruction at `pc` with keys resolved in the publishing runtime.
    pub fn instruction(&self, pc: usize) -> Option<Insn> {
        self.code.get(pc).map(|&insn| self.resolve(insn))
    }

    /// All instructions with keys resolved in the publishing runtime.
    pub fn instructions(&self) -> impl ExactSizeIterator<Item = Insn> + '_ {
        self.code.iter().map(|&insn| self.resolve(insn))
    }

    #[inline(always)]
    pub(crate) fn resolve(&self, insn: Insn) -> Insn {
        #[cfg(feature = "static-code")]
        let insn = self.code.resolve(insn);
        insn
    }

    /// The first operand temporary, `T(0)`: after the locals, or after the
    /// spill register when the locals do not all fit in the window.
    #[inline]
    pub const fn temp_base(&self) -> u32 {
        if self.spill_register != NO_SPILL {
            self.spill_register as u32 + 1
        } else {
            1 + self.parameter_count as u32 + self.local_count as u32
        }
    }

    #[inline]
    pub const fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
}

/// Marks a [`CodeUnitId`] of a unit compiled at run time, which the heap
/// owns.
pub(crate) const DYNAMIC: u32 = 1 << 31;

impl CodeUnitId {
    /// Whether the unit was compiled at run time: the heap owns it and
    /// frees it once no bytecode record names it.
    #[inline]
    pub const fn is_dynamic(self) -> bool {
        self.0 & DYNAMIC != 0
    }
}

/// A borrowed code unit: a unit of the [`CodeStore`] for the store's
/// lifetime, or a counted reference to a unit the heap owns, which keeps it
/// alive while the loop runs it across a collection.
pub enum UnitRef<'a> {
    Static(&'a CodeUnit),
    Dynamic(alloc::rc::Rc<CodeUnit>),
}

impl core::ops::Deref for UnitRef<'_> {
    type Target = CodeUnit;

    #[inline(always)]
    fn deref(&self) -> &CodeUnit {
        match self {
            UnitRef::Static(unit) => unit,
            UnitRef::Dynamic(unit) => unit,
        }
    }
}

/// The units published before the program runs. It lives in the runtime
/// beside the heap, not in it, so the main loop can hold `&[Insn]` across
/// heap calls; units compiled at run time live in the heap
/// ([`DynamicUnits`](crate::heap::code::DynamicUnits)).
#[derive(Default)]
pub struct CodeStore {
    units: Vec<StoredUnit>,
}

struct StoredUnit {
    unit: CodeUnit,
    call: call_plan::CallPlan,
}

impl CodeStore {
    /// Validates `unit` and appends it. Its cache entries are the caller's:
    /// [`Runtime::publish`](crate::Runtime::publish) reserves them.
    pub fn publish(&mut self, unit: CodeUnit) -> Result<CodeUnitId, ValidateError> {
        validate::validate(&unit, &|id| self.lookup(id))?;
        Ok(self.push(unit))
    }

    /// Appends a validated unit.
    pub(crate) fn push(&mut self, unit: CodeUnit) -> CodeUnitId {
        let id = u32::try_from(self.units.len())
            .ok()
            .filter(|&id| id < DYNAMIC)
            .expect("code store overflow");
        let call = call_plan::CallPlan::of(&unit);
        self.units.push(StoredUnit { unit, call });
        CodeUnitId(id)
    }

    /// The unit `id`, if it is a unit of this store.
    pub fn lookup(&self, id: CodeUnitId) -> Option<&CodeUnit> {
        if id.is_dynamic() {
            return None;
        }
        self.units.get(id.0 as usize).map(|entry| &entry.unit)
    }

    /// The static unit `id`.
    #[inline]
    pub fn get(&self, id: CodeUnitId) -> &CodeUnit {
        debug_assert!(!id.is_dynamic(), "a unit of the code store");
        &self.units[id.0 as usize].unit
    }

    #[inline]
    pub(crate) fn call_entry(&self, id: CodeUnitId) -> (&CodeUnit, &call_plan::CallPlan) {
        debug_assert!(!id.is_dynamic(), "a static call plan");
        let entry = &self.units[id.0 as usize];
        (&entry.unit, &entry.call)
    }

    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub(crate) fn header_bytes(&self) -> usize {
        self.units.capacity() * size_of::<StoredUnit>()
    }

    /// Logical instruction bytes executed from static slices. A slice
    /// published twice counts twice, just as in the memory report.
    #[cfg(feature = "static-code")]
    pub fn borrowed_instruction_bytes(&self) -> usize {
        self.units()
            .filter_map(|(_, unit)| unit.code.borrowed())
            .map(core::mem::size_of_val)
            .fold(0, usize::saturating_add)
    }

    /// Every unit with its id, in publication order.
    pub fn units(&self) -> impl Iterator<Item = (CodeUnitId, &CodeUnit)> {
        self.units
            .iter()
            .enumerate()
            .map(|(index, entry)| (CodeUnitId(index as u32), &entry.unit))
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// `id` and its descendants in pre-order ([`Units::tree`]).
    pub fn tree(&self, id: CodeUnitId) -> Vec<CodeUnitId> {
        tree(id, |id| &self.get(id).children[..])
    }
}

/// `id` and its descendants in pre-order, as `children` gives them.
fn tree<'a>(id: CodeUnitId, children: impl Fn(CodeUnitId) -> &'a [CodeUnitId]) -> Vec<CodeUnitId> {
    let mut order = Vec::new();
    let mut pending = vec![id];
    while let Some(id) = pending.pop() {
        order.push(id);
        pending.extend(children(id).iter().rev());
    }
    order
}

/// Every unit the runtime holds, static and dynamic, for reading.
#[derive(Clone, Copy)]
pub struct Units<'a> {
    pub(crate) code: &'a CodeStore,
    pub(crate) dynamic: &'a crate::heap::code::DynamicUnits,
}

impl<'a> Units<'a> {
    /// The unit `id`.
    #[inline]
    pub fn get(self, id: CodeUnitId) -> UnitRef<'a> {
        if id.is_dynamic() {
            return UnitRef::Dynamic(self.dynamic.get(id));
        }
        UnitRef::Static(self.code.get(id))
    }

    /// The unit `id`, if it is published.
    pub fn lookup(self, id: CodeUnitId) -> Option<&'a CodeUnit> {
        if id.is_dynamic() {
            return self.dynamic.lookup(id);
        }
        self.code.lookup(id)
    }

    /// `id` and its descendants in pre-order: the order in which
    /// [`Runtime::instantiate`](crate::Runtime::instantiate) takes their
    /// constant tables.
    pub fn tree(self, id: CodeUnitId) -> Vec<CodeUnitId> {
        tree(id, |id| {
            &self.lookup(id).expect("a published unit").children[..]
        })
    }

    /// Every unit with its id: the static ones in publication order, then
    /// the live dynamic ones by slot.
    pub fn all(self) -> impl Iterator<Item = (CodeUnitId, &'a CodeUnit)> {
        self.code.units().chain(self.dynamic.units())
    }
}

impl CodeUnit {
    /// The distinct atoms the instructions name as property keys, with the
    /// function's name: what a live dynamic unit keeps alive.
    pub(crate) fn key_atoms(&self) -> Box<[crate::value::StringId]> {
        let mut atoms: Vec<crate::value::StringId> = self.key_atom_uses().collect();
        atoms.sort_unstable();
        atoms.dedup();
        atoms.into()
    }

    /// Every atom the instructions name as a property key, and the
    /// function's name, once per use.
    pub(crate) fn key_atom_uses(&self) -> impl Iterator<Item = crate::value::StringId> + '_ {
        use crate::heap::atom::KeyKind;
        self.code
            .iter()
            .filter(|insn| insn.has_key())
            .filter_map(|&insn| match self.resolve(insn).key().kind() {
                KeyKind::String(id) => Some(id),
                _ => None,
            })
            .chain(self.name_atom)
    }

    /// Bytes owned exclusively by this unit in instructions, tables, positions
    /// and unshared source text. Shared source buffers and cache storage are
    /// charged once by their owning store (`DynamicUnits` / `IcStore`).
    pub fn bytes(&self) -> usize {
        size_of::<CodeUnit>() + core::mem::size_of_val(&*self.code) + self.table_bytes()
    }

    pub(crate) fn table_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.children)
            + core::mem::size_of_val(&*self.captures)
            + self.debug_name.len()
            + self.metadata().map_or(0, UnitMetadata::bytes)
    }
}
