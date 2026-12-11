//! String records: flat, or a rope.
//!
//! The flat representation is canonical: a string whose code units all fit
//! in one byte is always `OneByte`, so two records with equal content have
//! equal representations. A rope is a concatenation of two strings that
//! flattens on the first use of its units ([`super::Heap::string`]); its
//! length and width are known without flattening.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::cell::{Cell, OnceCell};

use super::arena::Record;
use super::object::NONE;

/// Maximum byte length stored inline in a [`StringRepr`] without a separate
/// heap allocation (fits inside the 24-byte `OnceCell<StringRepr>` slot).
pub const INLINE_ONE_BYTE_MAX: usize = 22;

/// Maximum UTF-16 code-unit length stored inline in a [`StringRepr`].
pub const INLINE_TWO_BYTE_MAX: usize = 10;

/// Borrowed view of a canonical flat string's units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringSlice<'a> {
    OneByte(&'a [u8]),
    TwoByte(&'a [u16]),
}

#[derive(Clone, Debug)]
pub enum StringRepr {
    InlineOneByte {
        len: u8,
        bytes: [u8; INLINE_ONE_BYTE_MAX],
    },
    InlineTwoByte {
        len: u8,
        units: [u16; INLINE_TWO_BYTE_MAX],
    },
    OneByte(Box<[u8]>),
    TwoByte(Box<[u16]>),
}

const _: () = assert!(size_of::<StringRepr>() == 24);
const _: () = assert!(size_of::<Option<StringRepr>>() == 24);
const _: () = assert!(size_of::<OnceCell<StringRepr>>() == 24);

impl PartialEq for StringRepr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for StringRepr {}

/// Slice-backed UTF-16 code-unit iterator over a [`StringRepr`].
/// Matches the 4-variant representation once up front so the inner loop
/// iterates directly over `&[u8]` or `&[u16]`.
pub enum StringUnits<'a> {
    OneByte(core::slice::Iter<'a, u8>),
    TwoByte(core::slice::Iter<'a, u16>),
}

impl Iterator for StringUnits<'_> {
    type Item = u16;

    #[inline(always)]
    fn next(&mut self) -> Option<u16> {
        match self {
            StringUnits::OneByte(iter) => iter.next().map(|&b| u16::from(b)),
            StringUnits::TwoByte(iter) => iter.next().copied(),
        }
    }

    #[inline(always)]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.len();
        (len, Some(len))
    }

    #[inline]
    fn fold<B, F>(self, init: B, mut f: F) -> B
    where
        F: FnMut(B, u16) -> B,
    {
        match self {
            StringUnits::OneByte(iter) => iter.fold(init, |acc, &b| f(acc, u16::from(b))),
            StringUnits::TwoByte(iter) => iter.fold(init, |acc, &u| f(acc, u)),
        }
    }
}

impl ExactSizeIterator for StringUnits<'_> {
    #[inline(always)]
    fn len(&self) -> usize {
        match self {
            StringUnits::OneByte(iter) => iter.len(),
            StringUnits::TwoByte(iter) => iter.len(),
        }
    }
}

impl StringRepr {
    #[inline]
    pub const fn empty() -> StringRepr {
        StringRepr::InlineOneByte {
            len: 0,
            bytes: [0; INLINE_ONE_BYTE_MAX],
        }
    }

    #[inline]
    pub fn from_one_byte(bytes: &[u8]) -> StringRepr {
        if bytes.len() <= INLINE_ONE_BYTE_MAX {
            let mut buf = [0u8; INLINE_ONE_BYTE_MAX];
            buf[..bytes.len()].copy_from_slice(bytes);
            StringRepr::InlineOneByte {
                len: bytes.len() as u8,
                bytes: buf,
            }
        } else {
            StringRepr::OneByte(bytes.into())
        }
    }

    #[inline]
    pub fn from_one_byte_vec(bytes: Vec<u8>) -> StringRepr {
        if bytes.len() <= INLINE_ONE_BYTE_MAX {
            Self::from_one_byte(&bytes)
        } else {
            StringRepr::OneByte(bytes.into_boxed_slice())
        }
    }

    #[inline]
    pub fn from_two_byte(units: &[u16]) -> StringRepr {
        if units.len() <= INLINE_TWO_BYTE_MAX {
            let mut buf = [0u16; INLINE_TWO_BYTE_MAX];
            buf[..units.len()].copy_from_slice(units);
            StringRepr::InlineTwoByte {
                len: units.len() as u8,
                units: buf,
            }
        } else {
            StringRepr::TwoByte(units.into())
        }
    }

    pub fn from_text(text: &str) -> StringRepr {
        if text.is_ascii() {
            return Self::from_one_byte(text.as_bytes());
        }
        if text.len() <= INLINE_ONE_BYTE_MAX * 3 {
            let mut stack = [0u16; INLINE_ONE_BYTE_MAX * 2];
            let mut n = 0;
            for unit in text.encode_utf16() {
                if n == stack.len() {
                    let units: Vec<u16> = text.encode_utf16().collect();
                    return StringRepr::from_units(&units);
                }
                stack[n] = unit;
                n += 1;
            }
            return StringRepr::from_units(&stack[..n]);
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        StringRepr::from_units(&units)
    }

    pub fn from_units(units: &[u16]) -> StringRepr {
        if units.iter().all(|&unit| unit <= 0xFF) {
            if units.len() <= INLINE_ONE_BYTE_MAX {
                let mut buf = [0u8; INLINE_ONE_BYTE_MAX];
                for (dst, &unit) in buf.iter_mut().zip(units.iter()) {
                    *dst = unit as u8;
                }
                StringRepr::InlineOneByte {
                    len: units.len() as u8,
                    bytes: buf,
                }
            } else {
                StringRepr::OneByte(units.iter().map(|&unit| unit as u8).collect())
            }
        } else {
            Self::from_two_byte(units)
        }
    }

    #[inline]
    pub fn as_slice(&self) -> StringSlice<'_> {
        match self {
            StringRepr::InlineOneByte { len, bytes } => {
                StringSlice::OneByte(&bytes[..usize::from(*len)])
            }
            StringRepr::OneByte(bytes) => StringSlice::OneByte(bytes),
            StringRepr::InlineTwoByte { len, units } => {
                StringSlice::TwoByte(&units[..usize::from(*len)])
            }
            StringRepr::TwoByte(units) => StringSlice::TwoByte(units),
        }
    }

    #[inline]
    pub fn as_one_byte(&self) -> Option<&[u8]> {
        match self {
            StringRepr::InlineOneByte { len, bytes } => Some(&bytes[..usize::from(*len)]),
            StringRepr::OneByte(bytes) => Some(bytes),
            StringRepr::InlineTwoByte { .. } | StringRepr::TwoByte(_) => None,
        }
    }

    #[inline]
    pub fn as_two_byte(&self) -> Option<&[u16]> {
        match self {
            StringRepr::InlineTwoByte { len, units } => Some(&units[..usize::from(*len)]),
            StringRepr::TwoByte(units) => Some(units),
            StringRepr::InlineOneByte { .. } | StringRepr::OneByte(_) => None,
        }
    }

    #[inline]
    pub fn is_one_byte(&self) -> bool {
        matches!(
            self,
            StringRepr::InlineOneByte { .. } | StringRepr::OneByte(_)
        )
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            StringRepr::InlineOneByte { len, .. } | StringRepr::InlineTwoByte { len, .. } => {
                usize::from(*len)
            }
            StringRepr::OneByte(bytes) => bytes.len(),
            StringRepr::TwoByte(units) => units.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub fn unit(&self, index: usize) -> u16 {
        match self {
            StringRepr::InlineOneByte { len, bytes } => {
                u16::from(bytes[..usize::from(*len)][index])
            }
            StringRepr::OneByte(bytes) => u16::from(bytes[index]),
            StringRepr::InlineTwoByte { len, units } => units[..usize::from(*len)][index],
            StringRepr::TwoByte(units) => units[index],
        }
    }

    #[inline(always)]
    pub fn units(&self) -> StringUnits<'_> {
        match self.as_slice() {
            StringSlice::OneByte(bytes) => StringUnits::OneByte(bytes.iter()),
            StringSlice::TwoByte(units) => StringUnits::TwoByte(units.iter()),
        }
    }

    /// Appends this string's UTF-16 code units into `out`, using a direct slice
    /// copy for two-byte strings and a tight loop for one-byte strings.
    #[inline]
    pub fn extend_units(&self, out: &mut Vec<u16>) {
        match self.as_slice() {
            StringSlice::OneByte(bytes) => out.extend(bytes.iter().map(|&b| u16::from(b))),
            StringSlice::TwoByte(units) => out.extend_from_slice(units),
        }
    }

    /// Copies this string's UTF-16 code units into a freshly allocated `Vec<u16>`.
    #[inline]
    pub fn to_units_vec(&self) -> Vec<u16> {
        match self.as_slice() {
            StringSlice::OneByte(bytes) => bytes.iter().map(|&b| u16::from(b)).collect(),
            StringSlice::TwoByte(units) => units.to_vec(),
        }
    }

    /// Logical byte width of the canonical units (whether inline or heap-boxed).
    pub fn content_bytes(&self) -> usize {
        match self {
            StringRepr::InlineOneByte { len, .. } => usize::from(*len),
            StringRepr::InlineTwoByte { len, .. } => usize::from(*len) * 2,
            StringRepr::OneByte(bytes) => bytes.len(),
            StringRepr::TwoByte(units) => units.len() * 2,
        }
    }

    /// Out-of-line heap bytes owned outside [`StringRecord`]; zero for inline
    /// short strings.
    #[inline]
    pub fn heap_bytes(&self) -> usize {
        match self {
            StringRepr::InlineOneByte { .. } | StringRepr::InlineTwoByte { .. } => 0,
            StringRepr::OneByte(bytes) => bytes.len(),
            StringRepr::TwoByte(units) => units.len() * 2,
        }
    }

    /// Lossy conversion for diagnostics and tests.
    pub fn to_rust_string(&self) -> String {
        match self.as_slice() {
            StringSlice::OneByte(bytes) => bytes.iter().map(|&byte| char::from(byte)).collect(),
            StringSlice::TwoByte(units) => String::from_utf16_lossy(units),
        }
    }

    /// The canonical array index (`0 ..= 2^32 - 2`) this string spells, if any.
    pub fn array_index(&self) -> Option<u32> {
        match self.as_slice() {
            StringSlice::OneByte(bytes) => {
                array_index(bytes.len(), bytes.iter().map(|&b| u16::from(b)))
            }
            StringSlice::TwoByte(units) => array_index(units.len(), units.iter().copied()),
        }
    }

    pub fn content_hash(&self) -> u32 {
        match self.as_slice() {
            StringSlice::OneByte(bytes) => content_hash(bytes.iter().map(|&b| u16::from(b))),
            StringSlice::TwoByte(units) => content_hash(units.iter().copied()),
        }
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
        let one_byte = repr.is_one_byte();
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

    /// The bytes a flattened rope holds out of line, which the heap counts
    /// (the arena counted the rope as empty).
    pub(crate) fn flattened_rope_bytes(&self) -> usize {
        match self.flat.get() {
            Some(flat) if self.born_rope => flat.heap_bytes(),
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

    #[cfg(feature = "snapshot-encode")]
    pub(crate) fn cached_hash(&self) -> u32 {
        self.hash.get()
    }

    pub(crate) fn from_snapshot(
        repr: StringRepr,
        hash: u32,
        is_atom: bool,
        keep: AtomKeep,
        array_index: u32,
    ) -> Self {
        let len = repr.len() as u32;
        let one_byte = repr.is_one_byte();
        StringRecord {
            flat: OnceCell::from(repr),
            len,
            one_byte,
            born_rope: false,
            hash: Cell::new(hash),
            is_atom,
            keep,
            array_index,
        }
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
    const TRACK_RC: bool = true;

    fn vacant() -> Self {
        StringRecord::new(StringRepr::empty())
    }

    fn extra_bytes(&self) -> usize {
        match self.flat.get() {
            Some(flat) if !self.born_rope => flat.heap_bytes(),
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn representation_is_canonical() {
        assert_eq!(
            StringRepr::from_text("abc"),
            StringRepr::from_one_byte(b"abc")
        );
        assert!(matches!(
            StringRepr::from_text("abc"),
            StringRepr::InlineOneByte { len: 3, .. }
        ));
        assert_eq!(StringRepr::from_text("abc").heap_bytes(), 0);
        let long = "a".repeat(INLINE_ONE_BYTE_MAX + 1);
        assert!(matches!(
            StringRepr::from_text(&long),
            StringRepr::OneByte(_)
        ));
        assert_eq!(
            StringRepr::from_text(&long).heap_bytes(),
            INLINE_ONE_BYTE_MAX + 1
        );
        assert_eq!(
            StringRepr::from_text("caf\u{e9}"),
            StringRepr::from_units(&[99, 97, 102, 0xE9])
        );
        assert!(matches!(
            StringRepr::from_text("\u{3b1}"),
            StringRepr::InlineTwoByte { len: 1, .. }
        ));
        assert_eq!(StringRepr::from_text("\u{3b1}").heap_bytes(), 0);
        let long_wide = "\u{3b1}".repeat(INLINE_TWO_BYTE_MAX + 1);
        assert!(matches!(
            StringRepr::from_text(&long_wide),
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
