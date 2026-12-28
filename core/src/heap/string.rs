//! String records: flat, or a rope.
//!
//! The flat representation is canonical: a string whose code units all fit
//! in one byte is always `OneByte`, so two records with equal content have
//! equal representations. A rope is a concatenation of two strings that
//! flattens on the first use of its units ([`super::Heap::string`]); its
//! length and width are known without flattening.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::cell::{Cell, OnceCell};
use core::ops::Deref;

use super::arena::Record;
use super::object::NONE;
use super::{Heap, HeapError, Need};
use crate::value::{StringId, Value};

/// Length tag (`0..=22`) for [`Latin1::Inline`], exposing 233 niche values so
/// `OnceCell<StringRepr>` stays 24 bytes and `StringRecord` stays `<= 40` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InlineLen {
    L0 = 0,
    L1 = 1,
    L2 = 2,
    L3 = 3,
    L4 = 4,
    L5 = 5,
    L6 = 6,
    L7 = 7,
    L8 = 8,
    L9 = 9,
    L10 = 10,
    L11 = 11,
    L12 = 12,
    L13 = 13,
    L14 = 14,
    L15 = 15,
    L16 = 16,
    L17 = 17,
    L18 = 18,
    L19 = 19,
    L20 = 20,
    L21 = 21,
    L22 = 22,
}

impl InlineLen {
    #[inline(always)]
    const fn from_usize(len: usize) -> Self {
        match len {
            0 => Self::L0,
            1 => Self::L1,
            2 => Self::L2,
            3 => Self::L3,
            4 => Self::L4,
            5 => Self::L5,
            6 => Self::L6,
            7 => Self::L7,
            8 => Self::L8,
            9 => Self::L9,
            10 => Self::L10,
            11 => Self::L11,
            12 => Self::L12,
            13 => Self::L13,
            14 => Self::L14,
            15 => Self::L15,
            16 => Self::L16,
            17 => Self::L17,
            18 => Self::L18,
            19 => Self::L19,
            20 => Self::L20,
            21 => Self::L21,
            22 => Self::L22,
            _ => panic!("inline Latin-1 length exceeds 22"),
        }
    }
}

/// Maximum byte length stored inline inside [`Latin1::Inline`] without heap
/// allocation.
pub const MAX_INLINE_LATIN1: usize = 22;

/// Flat Latin-1 bytes. Builtin names and firmware strings already have
/// permanent storage; short runtime strings (`<= 22` bytes) live inline in the
/// string record without a separate heap allocation.
#[derive(Clone, Debug, Eq)]
pub enum Latin1 {
    Inline {
        len: InlineLen,
        bytes: [u8; MAX_INLINE_LATIN1],
    },
    Owned(Box<[u8]>),
    Static(&'static [u8]),
}

impl Latin1 {
    #[inline]
    pub fn from_slice(src: &[u8]) -> Self {
        if src.len() <= MAX_INLINE_LATIN1 {
            let mut bytes = [0u8; MAX_INLINE_LATIN1];
            bytes[..src.len()].copy_from_slice(src);
            Self::Inline {
                len: InlineLen::from_usize(src.len()),
                bytes,
            }
        } else {
            Self::Owned(src.into())
        }
    }
}

impl Deref for Latin1 {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Self::Inline { len, bytes } => &bytes[..(*len as usize)],
            Self::Owned(bytes) => bytes,
            Self::Static(bytes) => bytes,
        }
    }
}

impl PartialEq for Latin1 {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl From<&[u8]> for Latin1 {
    #[inline]
    fn from(bytes: &[u8]) -> Self {
        Self::from_slice(bytes)
    }
}

impl From<Vec<u8>> for Latin1 {
    #[inline]
    fn from(bytes: Vec<u8>) -> Self {
        if bytes.len() <= MAX_INLINE_LATIN1 {
            Self::from_slice(&bytes)
        } else {
            Self::Owned(bytes.into())
        }
    }
}

impl From<Box<[u8]>> for Latin1 {
    fn from(bytes: Box<[u8]>) -> Self {
        Self::Owned(bytes)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StringRepr {
    OneByte(Latin1),
    TwoByte(Box<[u16]>),
}

impl StringRepr {
    pub fn from_static(text: &'static str) -> StringRepr {
        if text.is_ascii() {
            StringRepr::OneByte(Latin1::Static(text.as_bytes()))
        } else {
            Self::from_text(text)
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
            Self::one_byte_from_units(units)
        } else {
            StringRepr::TwoByte(units.into())
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) fn from_units_with_width(units: &[u16], one_byte: bool) -> StringRepr {
        if one_byte {
            debug_assert!(units.iter().all(|&unit| unit <= 0xFF));
            Self::one_byte_from_units(units)
        } else {
            debug_assert!(units.iter().any(|&unit| unit > 0xFF));
            StringRepr::TwoByte(units.into())
        }
    }

    #[inline(always)]
    fn one_byte_from_units(units: &[u16]) -> StringRepr {
        if units.len() <= MAX_INLINE_LATIN1 {
            let mut bytes = [0u8; MAX_INLINE_LATIN1];
            for (dst, &unit) in bytes.iter_mut().zip(units.iter()) {
                *dst = unit as u8;
            }
            return StringRepr::OneByte(Latin1::Inline {
                len: InlineLen::from_usize(units.len()),
                bytes,
            });
        }
        StringRepr::OneByte(Latin1::Owned(
            units.iter().map(|&unit| unit as u8).collect(),
        ))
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

    /// Payload to admit and charge to the arena, excluding read-only data.
    pub(super) fn owned_bytes(&self) -> usize {
        match self {
            Self::OneByte(Latin1::Inline { .. }) => 0,
            Self::OneByte(Latin1::Owned(bytes)) => bytes.len(),
            Self::OneByte(Latin1::Static(_)) => 0,
            Self::TwoByte(units) => core::mem::size_of_val(&**units),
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

const FNV_OFFSET: u32 = 0x811C_9DC5;
const FNV_PRIME: u32 = 0x0100_0193;

#[inline]
fn hash_step(hash: u32, unit: u16) -> u32 {
    (hash ^ u32::from(unit)).wrapping_mul(FNV_PRIME)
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
    let mut hash = FNV_OFFSET;
    for unit in units {
        hash = hash_step(hash, unit);
    }
    hash
}

/// Content hash of `units`, and whether every unit fits in one byte.
#[inline]
pub(super) fn hash_units(units: &[u16]) -> (u32, bool) {
    let mut hash = FNV_OFFSET;
    let mut wide = 0u16;
    for &unit in units {
        wide |= unit;
        hash = hash_step(hash, unit);
    }
    (hash, wide <= 0xFF)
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
    pub(super) born_rope: bool,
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

    pub(crate) fn flat(&self) -> Option<&StringRepr> {
        self.flat.get()
    }

    pub(crate) fn set_flat(&self, repr: StringRepr) {
        let _ = self.flat.set(repr);
    }

    pub(super) fn deferred_bytes(&self) -> u64 {
        if self.flat.get().is_none() {
            u64::from(self.len) * if self.one_byte { 1 } else { 2 }
        } else {
            0
        }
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
        // Vacant slots are never traced. An empty cell owns no payload.
        Self::rope(0, true)
    }

    fn extra_bytes(&self) -> usize {
        match self.flat.get() {
            Some(flat) if !self.born_rope => flat.owned_bytes(),
            _ => 0,
        }
    }
}

impl Heap {
    /// Join the given numbers of units, repeating each nonempty input as
    /// needed. Admit the final representation before allocating a buffer.
    pub(crate) fn join_strings<const N: usize>(
        &mut self,
        parts: [(StringId, usize); N],
    ) -> Result<StringId, HeapError> {
        let len = parts.iter().map(|&(_, count)| count).sum::<usize>();
        let one_byte = parts.iter().all(|&(id, count)| {
            self.string_is_one_byte(id)
                || (count < self.string_len(id)
                    && self.string(id).repr().units().take(count).all(|u| u <= 255))
        });
        let need = Need {
            strings: 1,
            extra: if one_byte {
                len
            } else {
                len.checked_mul(2).ok_or(HeapError::OutOfMemory)?
            },
            ..Need::default()
        };
        self.safepoint(&need, &parts.map(|(id, _)| Value::string(id)))?;
        let repr = if one_byte {
            StringRepr::OneByte(Latin1::Owned(self.join_units(&parts, len, |u| u as u8)?))
        } else {
            StringRepr::TwoByte(self.join_units(&parts, len, |u| u)?)
        };
        Ok(StringId(
            self.strings
                .alloc(StringRecord::new(repr), &mut self.gc.room),
        ))
    }

    fn join_units<T: Copy>(
        &self,
        parts: &[(StringId, usize)],
        len: usize,
        convert: impl Fn(u16) -> T,
    ) -> Result<Box<[T]>, HeapError> {
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| HeapError::OutOfMemory)?;
        for &(id, count) in parts {
            let start = out.len();
            let source = self.string(id).repr();
            debug_assert!(count == 0 || !source.is_empty());
            out.extend(source.units().take(count).map(&convert));
            // Double the prefix already written, then copy the last fraction.
            while out.len() < start + count {
                let n = (out.len() - start).min(start + count - out.len());
                out.extend_from_within(start..start + n);
            }
        }
        Ok(out.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_does_not_change_string_or_atom_identity() {
        const TEXT: &str = "readOnlyName";
        const LONG_TEXT: &str = "readOnlyNameLongEnoughForHeap";
        let borrowed = StringRepr::from_static(TEXT);
        let owned = StringRepr::from_text(TEXT);
        assert_eq!(borrowed, owned);
        assert_eq!(borrowed.content_hash(), owned.content_hash());
        assert_eq!(borrowed.content_bytes(), TEXT.len());
        assert_eq!(StringRecord::new(borrowed).extra_bytes(), 0);
        // Short Latin-1 strings (<= MAX_INLINE_LATIN1) are stored inline.
        assert_eq!(StringRecord::new(owned).extra_bytes(), 0);
        let borrowed_long = StringRepr::from_static(LONG_TEXT);
        let owned_long = StringRepr::from_text(LONG_TEXT);
        assert_eq!(borrowed_long, owned_long);
        assert_eq!(borrowed_long.content_hash(), owned_long.content_hash());
        assert_eq!(borrowed_long.content_bytes(), LONG_TEXT.len());
        assert_eq!(StringRecord::new(borrowed_long).extra_bytes(), 0);
        assert_eq!(StringRecord::new(owned_long).extra_bytes(), LONG_TEXT.len());
        for text in ["café", "音乐", "🎼"] {
            assert_eq!(StringRepr::from_static(text), StringRepr::from_text(text));
        }
        let mut heap = Heap::default();
        let atom = heap.intern_static(TEXT).unwrap();
        heap.roots().push(Value::string(atom));
        assert_eq!(heap.intern(TEXT), Ok(atom));
        assert_eq!(heap.intern_latin1(TEXT.as_bytes()), Ok(atom));
        let rope = heap.alloc_rope(atom, atom).unwrap();
        heap.roots().push(Value::string(rope));
        heap.collect();
        assert_eq!(heap.string_text(rope), TEXT.repeat(2));
        heap.collect(); // Discard the two halves of the now-flat rope.
        heap.verify();
    }

    #[test]
    fn a_static_payload_needs_only_room_for_its_record() {
        static BYTES: &[u8; 8192] = &[b'a'; 8192];
        let mut heap = Heap::default();
        heap.gc_mut().limits.max_bytes = heap.bytes() + 1024;
        let owned = StringRepr::OneByte(BYTES.as_slice().into());
        assert_eq!(heap.alloc_string_repr(owned), Err(HeapError::OutOfMemory));
        let borrowed = StringRepr::OneByte(Latin1::Static(BYTES));
        let id = heap.alloc_string_repr(borrowed).unwrap();
        assert_eq!(heap.string_len(id), BYTES.len());
        assert!(heap.bytes() <= heap.gc().limits.max_bytes);
    }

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
