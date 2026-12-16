//! String records: flat, or a rope.
//!
//! The flat representation is canonical: a string whose code units all fit
//! in one byte is always `OneByte`, so two records with equal content have
//! equal representations. A rope is a concatenation of two strings that
//! flattens on the first use of its units ([`super::Heap::string`]); its
//! length and width are known without flattening.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::cell::{Cell, OnceCell};

use super::arena::{Arena, Record};
#[cfg(feature = "rom-realm")]
use super::gc::Room;
use super::object::NONE;
#[cfg(feature = "rom-realm")]
use crate::rom::RomString;

/// A borrowed view of a flat string's code units (either in Flash ROM or in
/// dynamic RAM).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringSlice<'a> {
    OneByte(&'a [u8]),
    TwoByte(&'a [u16]),
}

impl<'a> StringSlice<'a> {
    #[inline]
    pub const fn len(self) -> usize {
        match self {
            StringSlice::OneByte(bytes) => bytes.len(),
            StringSlice::TwoByte(units) => units.len(),
        }
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn unit(self, index: usize) -> u16 {
        match self {
            StringSlice::OneByte(bytes) => u16::from(bytes[index]),
            StringSlice::TwoByte(units) => units[index],
        }
    }

    #[inline]
    pub fn units(self) -> impl Iterator<Item = u16> + 'a {
        (0..self.len()).map(move |index| self.unit(index))
    }

    #[inline]
    pub const fn content_bytes(self) -> usize {
        match self {
            StringSlice::OneByte(bytes) => bytes.len(),
            StringSlice::TwoByte(units) => units.len() * 2,
        }
    }

    /// Lossy conversion for diagnostics and tests.
    pub fn to_rust_string(self) -> String {
        match self {
            StringSlice::OneByte(bytes) => bytes.iter().map(|&byte| char::from(byte)).collect(),
            StringSlice::TwoByte(units) => String::from_utf16_lossy(units),
        }
    }

    /// The canonical array index (`0 ..= 2^32 - 2`) this string spells, if any.
    pub fn array_index(self) -> Option<u32> {
        array_index(self.len(), self.units())
    }

    pub fn content_hash(self) -> u32 {
        content_hash(self.units())
    }

    pub fn to_owned_repr(self) -> StringRepr {
        match self {
            StringSlice::OneByte(bytes) => StringRepr::OneByte(bytes.into()),
            StringSlice::TwoByte(units) => StringRepr::TwoByte(units.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StringRepr {
    OneByte(Box<[u8]>),
    TwoByte(Box<[u16]>),
}

impl StringRepr {
    #[inline]
    pub fn as_slice(&self) -> StringSlice<'_> {
        match self {
            StringRepr::OneByte(bytes) => StringSlice::OneByte(bytes),
            StringRepr::TwoByte(units) => StringSlice::TwoByte(units),
        }
    }
    pub fn from_text(text: &str) -> StringRepr {
        if text.is_ascii() {
            return StringRepr::OneByte(text.as_bytes().into());
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        StringRepr::from_units(&units)
    }

    pub fn from_units(units: &[u16]) -> StringRepr {
        if units.iter().all(|&unit| unit <= 0xFF) {
            StringRepr::OneByte(units.iter().map(|&unit| unit as u8).collect())
        } else {
            StringRepr::TwoByte(units.into())
        }
    }

    pub fn len(&self) -> usize {
        match self {
            StringRepr::OneByte(bytes) => bytes.len(),
            StringRepr::TwoByte(units) => units.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn unit(&self, index: usize) -> u16 {
        match self {
            StringRepr::OneByte(bytes) => u16::from(bytes[index]),
            StringRepr::TwoByte(units) => units[index],
        }
    }

    pub fn units(&self) -> impl Iterator<Item = u16> + '_ {
        (0..self.len()).map(|index| self.unit(index))
    }

    pub fn content_bytes(&self) -> usize {
        match self {
            StringRepr::OneByte(bytes) => bytes.len(),
            StringRepr::TwoByte(units) => units.len() * 2,
        }
    }

    /// Lossy conversion for diagnostics and tests.
    pub fn to_rust_string(&self) -> String {
        match self {
            StringRepr::OneByte(bytes) => bytes.iter().map(|&byte| char::from(byte)).collect(),
            StringRepr::TwoByte(units) => String::from_utf16_lossy(units),
        }
    }

    /// The canonical array index (`0 ..= 2^32 - 2`) this string spells, if any.
    pub fn array_index(&self) -> Option<u32> {
        array_index(self.len(), self.units())
    }

    pub fn content_hash(&self) -> u32 {
        content_hash(self.units())
    }
}

/// The canonical array index (`0 ..= 2^32 - 2`) that `len` units spell, if any.
pub fn array_index(len: usize, mut units: impl Iterator<Item = u16>) -> Option<u32> {
    if len == 0 || len > 10 {
        return None;
    }
    let first = units.next()?;
    if first == u16::from(b'0') {
        return (len == 1).then_some(0);
    }
    let mut value: u64 = 0;
    for unit in core::iter::once(first).chain(units) {
        let digit = unit
            .checked_sub(u16::from(b'0'))
            .filter(|digit| *digit <= 9)?;
        value = value * 10 + u64::from(digit);
    }
    (value < u64::from(u32::MAX)).then_some(value as u32)
}

pub fn content_hash(units: impl Iterator<Item = u16>) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for unit in units {
        hash = (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193);
    }
    hash
}

/// What keeps an atom alive besides its holders.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AtomKeep {
    /// Nothing: it lives while a value, shape or unit names it.
    Weak,
    /// On `Heap::held_atoms`, until its compilation ends
    /// ([`super::AtomMode::Hold`]).
    Held,
    /// The heap's lifetime ([`super::AtomMode::Pin`]).
    Pinned,
}

pub struct StringRecord {
    /// The units; unset while the record is an unflattened rope (whose
    /// halves are in `Heap::ropes`).
    flat: OnceCell<StringRepr>,
    len: u32,
    one_byte: bool,
    born_rope: bool,
    /// Computed on first use; 0 means not yet computed.
    hash: Cell<u32>,
    pub is_atom: bool,
    /// What keeps an atom alive besides its holders.
    pub keep: AtomKeep,
    /// For atoms spelling an array index too large for an immediate
    /// `PropertyKey`: that index, else [`NONE`].
    pub array_index: u32,
}

const _: () = assert!(size_of::<StringRecord>() <= 40);

impl StringRecord {
    pub fn new(repr: StringRepr) -> Self {
        let len = repr.len() as u32;
        let one_byte = matches!(repr, StringRepr::OneByte(_));
        StringRecord {
            flat: OnceCell::from(repr),
            len,
            one_byte,
            born_rope: false,
            hash: Cell::new(0),
            is_atom: false,
            keep: AtomKeep::Weak,
            array_index: NONE,
        }
    }

    /// A rope `len` units long; the heap records its halves.
    pub fn rope(len: u32, one_byte: bool) -> Self {
        StringRecord {
            flat: OnceCell::new(),
            len,
            one_byte,
            born_rope: true,
            hash: Cell::new(0),
            is_atom: false,
            keep: AtomKeep::Weak,
            array_index: NONE,
        }
    }

    /// The units. A rope reached through [`super::Heap::string`] is flat.
    #[inline]
    pub fn repr(&self) -> &StringRepr {
        self.flat.get().expect("a flattened string")
    }

    /// Borrowed view of the units; works identically with or without
    /// `rom-realm`.
    #[inline]
    pub fn slice(&self) -> StringSlice<'_> {
        self.repr().as_slice()
    }

    #[inline]
    pub(crate) fn flat(&self) -> Option<&StringRepr> {
        self.flat.get()
    }

    pub(crate) fn set_flat(&self, repr: StringRepr) {
        let _ = self.flat.set(repr);
    }

    /// The bytes a flattened rope holds, which the heap counts (the arena
    /// counted the rope as empty).
    pub(crate) fn flattened_rope_bytes(&self) -> usize {
        match self.flat.get() {
            Some(flat) if self.born_rope => flat.content_bytes(),
            _ => 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn is_one_byte(&self) -> bool {
        self.one_byte
    }

    pub fn hash(&self) -> u32 {
        let cached = self.hash.get();
        if cached != 0 {
            return cached;
        }
        let hash = self.repr().content_hash().max(1);
        self.hash.set(hash);
        hash
    }
}

impl Record for StringRecord {
    fn vacant() -> Self {
        StringRecord::new(StringRepr::OneByte(Box::new([])))
    }

    fn extra_bytes(&self) -> usize {
        match self.flat.get() {
            Some(flat) if !self.born_rope => flat.content_bytes(),
            _ => 0,
        }
    }
}

#[cfg(not(feature = "rom-realm"))]
pub type StringArena = Arena<StringRecord>;

#[cfg(not(feature = "rom-realm"))]
impl Arena<StringRecord> {
    #[inline]
    pub fn len_of(&self, index: u32) -> usize {
        self.get(index).len()
    }

    #[inline]
    pub fn is_one_byte_of(&self, index: u32) -> bool {
        self.get(index).is_one_byte()
    }

    #[inline]
    pub fn array_index_of(&self, index: u32) -> u32 {
        self.get(index).array_index
    }

    #[inline]
    pub fn flat_of(&self, index: u32) -> Option<StringSlice<'_>> {
        self.get(index).flat().map(StringRepr::as_slice)
    }
}

/// Borrowed view of a flattened string record (either in ROM Flash or dynamic
/// RAM). Returned by [`super::Heap::string`] under `rom-realm`.
#[cfg(feature = "rom-realm")]
#[derive(Clone, Copy)]
pub struct StringRef<'a> {
    repr: StringSlice<'a>,
    hash: u32,
    ram_hash: Option<&'a Cell<u32>>,
    pub is_atom: bool,
    pub array_index: u32,
}

#[cfg(feature = "rom-realm")]
impl<'a> StringRef<'a> {
    #[inline]
    pub fn repr(&self) -> StringSlice<'a> {
        self.repr
    }

    #[inline]
    pub fn slice(&self) -> StringSlice<'a> {
        self.repr
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.repr.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.repr.is_empty()
    }

    #[inline]
    pub fn is_one_byte(&self) -> bool {
        matches!(self.repr, StringSlice::OneByte(_))
    }

    #[inline]
    pub fn hash(&self) -> u32 {
        if self.hash != 0 {
            return self.hash;
        }
        if let Some(cell) = self.ram_hash {
            let cached = cell.get();
            if cached != 0 {
                return cached;
            }
            let computed = self.repr.content_hash().max(1);
            cell.set(computed);
            computed
        } else {
            self.repr.content_hash().max(1)
        }
    }
}

/// Split ROM + RAM string arena: indices `0..rom.len()` reside in Flash
/// (`.rodata`), indices `>= rom.len()` in dynamic RAM.
#[cfg(feature = "rom-realm")]
pub struct StringArena {
    rom: &'static [RomString],
    rom_bytes: &'static [u8],
    rom_units: &'static [u16],
    /// Lazily materialized `&StringRepr` cache for legacy `string_repr()`
    /// callers on ROM strings. Never touched by internal engine code.
    rom_reprs: OnceCell<Box<[OnceCell<StringRepr>]>>,
    ram: Arena<StringRecord>,
}

#[cfg(feature = "rom-realm")]
impl Default for StringArena {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "rom-realm")]
impl StringArena {
    pub fn new() -> Self {
        StringArena {
            rom: &[],
            rom_bytes: &[],
            rom_units: &[],
            rom_reprs: OnceCell::new(),
            ram: Arena::new(),
        }
    }

    pub fn from_rom(
        rom: &'static [RomString],
        rom_bytes: &'static [u8],
        rom_units: &'static [u16],
    ) -> Self {
        let base = u32::try_from(rom.len()).expect("ROM string arena overflow");
        StringArena {
            rom,
            rom_bytes,
            rom_units,
            rom_reprs: OnceCell::new(),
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
    fn rom_slice(&self, record: &RomString) -> StringSlice<'static> {
        let start = record.data_start as usize;
        let end = start + record.data_len as usize;
        if record.one_byte {
            StringSlice::OneByte(&self.rom_bytes[start..end])
        } else {
            StringSlice::TwoByte(&self.rom_units[start..end])
        }
    }

    #[inline]
    pub fn rom_ref(&self, index: u32) -> StringRef<'static> {
        let record = &self.rom[index as usize];
        StringRef {
            repr: self.rom_slice(record),
            hash: record.hash,
            ram_hash: None,
            is_atom: record.is_atom,
            array_index: record.array_index,
        }
    }

    #[inline]
    pub fn ram_ref<'a>(&'a self, record: &'a StringRecord) -> StringRef<'a> {
        StringRef {
            repr: record.slice(),
            hash: record.hash.get(),
            ram_hash: Some(&record.hash),
            is_atom: record.is_atom,
            array_index: record.array_index,
        }
    }

    #[cold]
    #[inline(never)]
    pub fn rom_repr(&self, index: u32) -> &StringRepr {
        let slots = self.rom_reprs.get_or_init(|| {
            (0..self.rom.len())
                .map(|_| OnceCell::new())
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        slots[index as usize]
            .get_or_init(|| self.rom_slice(&self.rom[index as usize]).to_owned_repr())
    }

    #[inline]
    pub fn get_ram(&self, index: u32) -> &StringRecord {
        self.ram.get(index)
    }

    #[inline]
    pub fn get_ram_mut(&mut self, index: u32) -> &mut StringRecord {
        self.ram.get_mut(index)
    }

    #[inline]
    pub fn len_of(&self, index: u32) -> usize {
        if (index as usize) < self.rom.len() {
            self.rom[index as usize].data_len as usize
        } else {
            self.ram.get(index).len()
        }
    }

    #[inline]
    pub fn is_one_byte_of(&self, index: u32) -> bool {
        if (index as usize) < self.rom.len() {
            self.rom[index as usize].one_byte
        } else {
            self.ram.get(index).is_one_byte()
        }
    }

    #[inline]
    pub fn array_index_of(&self, index: u32) -> u32 {
        if (index as usize) < self.rom.len() {
            self.rom[index as usize].array_index
        } else {
            self.ram.get(index).array_index
        }
    }

    #[inline]
    pub fn flat_of(&self, index: u32) -> Option<StringSlice<'_>> {
        if (index as usize) < self.rom.len() {
            Some(self.rom_slice(&self.rom[index as usize]))
        } else {
            self.ram.get(index).flat().map(StringRepr::as_slice)
        }
    }

    #[inline(always)]
    pub fn alloc(&mut self, value: StringRecord, room: &mut Room) -> u32 {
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

    #[track_caller]
    pub fn free(&mut self, index: u32) -> StringRecord {
        self.ram.free(index)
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

    pub fn bytes(&self) -> usize {
        self.ram.bytes()
    }

    pub fn used_bytes(&self) -> usize {
        self.ram.used_bytes()
    }

    #[inline]
    #[track_caller]
    pub fn mark(&mut self, index: u32) -> bool {
        if self.is_rom(index) {
            false
        } else {
            self.ram.mark(index)
        }
    }

    #[inline]
    pub fn is_marked(&self, index: u32) -> bool {
        if self.is_rom(index) {
            true
        } else {
            self.ram.is_marked(index)
        }
    }

    pub fn clear_marks(&mut self) {
        self.ram.clear_marks();
    }

    pub fn sweep(&mut self, dead: impl FnMut(u32, StringRecord)) -> usize {
        self.ram.sweep(dead)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn representation_is_canonical() {
        assert_eq!(
            StringRepr::from_text("abc"),
            StringRepr::OneByte(b"abc".to_vec().into())
        );
        assert_eq!(
            StringRepr::from_text("caf\u{e9}"),
            StringRepr::from_units(&[99, 97, 102, 0xE9])
        );
        assert!(matches!(
            StringRepr::from_text("\u{3b1}"),
            StringRepr::TwoByte(_)
        ));
        assert_eq!(StringRepr::from_text("\u{1F600}").len(), 2);
        assert_eq!(
            StringRepr::from_text("\u{3b1}x").to_rust_string(),
            "\u{3b1}x"
        );
    }

    #[test]
    fn array_index_is_canonical_u32_below_max() {
        let index = |text: &str| StringRepr::from_text(text).array_index();
        assert_eq!(index("0"), Some(0));
        assert_eq!(index("10"), Some(10));
        assert_eq!(index("4294967294"), Some(u32::MAX - 1));
        assert_eq!(index("4294967295"), None);
        assert_eq!(index("01"), None);
        assert_eq!(index(""), None);
        assert_eq!(index("-1"), None);
        assert_eq!(index("99999999999"), None);
    }
}
