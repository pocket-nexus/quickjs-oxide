//! Property keys and descriptors.

#![allow(private_interfaces)]

use std::cell::OnceCell;
use std::fmt;
use std::rc::Rc;

use super::RuntimeError;
use super::ops::{JsResult, View};
use super::value::{CallableRef, Slot, SymbolRef, Value};
use crate::engine::value::{JsString, JsStringError};

#[derive(Clone)]
pub(crate) struct CachedKey {
    pub(crate) key: oxide_core::PropertyKey,
    pub(crate) slot: Rc<Slot>,
}

/// A property key: a string, an array index or a symbol. Made by
/// [`Runtime::intern_property_key`](super::Runtime::intern_property_key),
/// [`PropertyKey::from_str`], [`PropertyKey::index`], or from a [`SymbolRef`];
/// property operations also accept `&str`, `u32`, `usize`, `SymbolRef`, and
/// [`WellKnownSymbol`] directly through [`IntoPropertyKey`].
#[derive(Clone)]
pub struct PropertyKey {
    pub(crate) key: Key,
    pub(crate) cached: OnceCell<CachedKey>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    String(JsString),
    Index(u32),
    Symbol(SymbolRef),
}

impl PartialEq for PropertyKey {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for PropertyKey {}

impl fmt::Debug for PropertyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PropertyKey").field(&self.key).finish()
    }
}

impl PropertyKey {
    pub(crate) fn uncached(key: Key) -> Self {
        PropertyKey {
            key,
            cached: OnceCell::new(),
        }
    }

    pub(crate) fn with_cache(key: Key, cached: CachedKey) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(cached);
        PropertyKey { key, cached: cell }
    }

    /// Parses `text` as a property key (an index when `text` is one's canonical
    /// form, otherwise a string key).
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(text: &str) -> Result<Self, JsStringError> {
        if let Some(index) = canonical_index_bytes(text.as_bytes()) {
            return Ok(Self::uncached(Key::Index(index)));
        }
        Ok(Self::uncached(Key::String(JsString::try_from_utf8(text)?)))
    }

    /// The key of the string `text` (an index when `text` is one's
    /// canonical form, as `ToPropertyKey` reads it).
    pub fn from_js_string(text: JsString) -> Self {
        if text.is_empty() || text.len() > 10 {
            return Self::uncached(Key::String(text));
        }
        if let Some(bytes) = text.flat_latin1() {
            return match canonical_index_bytes(bytes) {
                Some(index) => Self::uncached(Key::Index(index)),
                None => Self::uncached(Key::String(text)),
            };
        }
        let mut buf = [0u16; 10];
        for (slot, unit) in buf.iter_mut().zip(text.utf16_units()) {
            *slot = unit;
        }
        match canonical_index(&buf[..text.len()]) {
            Some(index) => Self::uncached(Key::Index(index)),
            None => Self::uncached(Key::String(text)),
        }
    }

    pub fn index(index: u32) -> Self {
        if index < u32::MAX {
            Self::uncached(Key::Index(index))
        } else {
            Self::uncached(Key::String(JsString::from_fresh_decimal_u32(index)))
        }
    }

    pub fn as_symbol(&self) -> Option<&SymbolRef> {
        match &self.key {
            Key::Symbol(symbol) => Some(symbol),
            _ => None,
        }
    }

    /// The key as a string; `None` for a symbol.
    pub fn to_js_string(&self) -> Option<JsString> {
        match &self.key {
            Key::String(text) => Some(text.clone()),
            Key::Index(index) => Some(JsString::from_fresh_decimal_u32(*index)),
            Key::Symbol(_) => None,
        }
    }
}

fn canonical_index_bytes(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 10 || (bytes.len() > 1 && bytes[0] == b'0') {
        return None;
    }
    let mut value: u64 = 0;
    for &byte in bytes {
        let digit = byte.checked_sub(b'0').filter(|&d| d < 10)?;
        value = value * 10 + u64::from(digit);
    }
    (value < u64::from(u32::MAX)).then_some(value as u32)
}

/// `CanonicalNumericIndexString` restricted to array indices: digits without
/// a leading zero, below `2^32 - 1`.
fn canonical_index(units: &[u16]) -> Option<u32> {
    if units.is_empty() || units.len() > 10 || (units.len() > 1 && units[0] == u16::from(b'0')) {
        return None;
    }
    let mut value: u64 = 0;
    for &unit in units {
        let digit = unit.checked_sub(u16::from(b'0')).filter(|&d| d < 10)?;
        value = value * 10 + u64::from(digit);
    }
    (value < u64::from(u32::MAX)).then_some(value as u32)
}

impl From<u32> for PropertyKey {
    fn from(index: u32) -> Self {
        PropertyKey::index(index)
    }
}

impl From<SymbolRef> for PropertyKey {
    fn from(symbol: SymbolRef) -> Self {
        PropertyKey::uncached(Key::Symbol(symbol))
    }
}

impl From<&SymbolRef> for PropertyKey {
    fn from(symbol: &SymbolRef) -> Self {
        PropertyKey::uncached(Key::Symbol(symbol.clone()))
    }
}

pub(crate) mod key_sealed {
    use super::super::ops::{JsResult, View};

    pub trait Sealed {
        fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey>;
    }
}

/// Any value that names a JavaScript property in [`Js`](super::Js) and
/// [`Runtime`](super::Runtime) property operations.
pub trait IntoPropertyKey: key_sealed::Sealed {}
impl<T: key_sealed::Sealed> IntoPropertyKey for T {}

impl key_sealed::Sealed for &PropertyKey {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.key(self)
    }
}

impl key_sealed::Sealed for PropertyKey {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.key(&self)
    }
}

impl key_sealed::Sealed for &str {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.key_str(self)
    }
}

impl key_sealed::Sealed for &String {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.key_str(self.as_str())
    }
}

impl key_sealed::Sealed for String {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.key_str(self.as_str())
    }
}

impl key_sealed::Sealed for u32 {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        if let Some(key) = oxide_core::PropertyKey::index(self) {
            return Ok(key);
        }
        let mut buf = [0u8; 10];
        let mut n = self;
        let mut pos = buf.len();
        while n > 0 {
            pos -= 1;
            buf[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        view.key_latin1(&buf[pos..])
    }
}

impl key_sealed::Sealed for usize {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        if let Ok(index) = u32::try_from(self) {
            index.into_core_key(view)
        } else {
            view.key_str(&self.to_string())
        }
    }
}

impl key_sealed::Sealed for &JsString {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.key_js_string(self)
    }
}

impl key_sealed::Sealed for JsString {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.key_js_string(&self)
    }
}

impl key_sealed::Sealed for &SymbolRef {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        let value = view.own(&self.slot)?;
        view.core
            .key_from_symbol(value)
            .ok_or(RuntimeError::Invariant("a symbol reference"))
    }
}

impl key_sealed::Sealed for SymbolRef {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        (&self).into_core_key(view)
    }
}

impl key_sealed::Sealed for WellKnownSymbol {
    #[inline]
    fn into_core_key(self, view: &mut View<'_>) -> JsResult<oxide_core::PropertyKey> {
        view.core
            .well_known_symbol_key(self.name())
            .ok_or(RuntimeError::Invariant("a well-known symbol"))
    }
}

/// A descriptor field: absent, or present with a value (`Present(undefined)`
/// and `Absent` mean different things).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DescriptorField<T> {
    #[default]
    Absent,
    Present(T),
}

impl<T> DescriptorField<T> {
    pub fn try_map<U, E>(
        &self,
        map: impl FnOnce(&T) -> Result<U, E>,
    ) -> Result<DescriptorField<U>, E> {
        match self {
            Self::Absent => Ok(DescriptorField::Absent),
            Self::Present(value) => map(value).map(DescriptorField::Present),
        }
    }

    pub const fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    pub const fn is_present(&self) -> bool {
        matches!(self, Self::Present(_))
    }

    pub const fn as_ref(&self) -> DescriptorField<&T> {
        match self {
            Self::Absent => DescriptorField::Absent,
            Self::Present(value) => DescriptorField::Present(value),
        }
    }

    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> DescriptorField<U> {
        match self {
            Self::Absent => DescriptorField::Absent,
            Self::Present(value) => DescriptorField::Present(map(value)),
        }
    }

    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Absent => None,
            Self::Present(value) => Some(value),
        }
    }
}

impl<T> From<Option<T>> for DescriptorField<T> {
    fn from(value: Option<T>) -> Self {
        match value {
            Some(value) => Self::Present(value),
            None => Self::Absent,
        }
    }
}

/// A present `get` or `set` field: a function or `undefined`.
#[derive(Clone, Debug, PartialEq)]
pub enum AccessorValue {
    Undefined,
    Callable(CallableRef),
}

/// A property descriptor for `[[DefineOwnProperty]]`, possibly partial.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OrdinaryPropertyDescriptor {
    pub value: DescriptorField<Value>,
    pub writable: DescriptorField<bool>,
    pub get: DescriptorField<AccessorValue>,
    pub set: DescriptorField<AccessorValue>,
    pub enumerable: DescriptorField<bool>,
    pub configurable: DescriptorField<bool>,
}

impl OrdinaryPropertyDescriptor {
    pub fn new() -> Self {
        Self::default()
    }

    /// A data property with every attribute present.
    pub fn data(value: Value, writable: bool, enumerable: bool, configurable: bool) -> Self {
        OrdinaryPropertyDescriptor {
            value: DescriptorField::Present(value),
            writable: DescriptorField::Present(writable),
            enumerable: DescriptorField::Present(enumerable),
            configurable: DescriptorField::Present(configurable),
            ..Self::default()
        }
    }
}

/// A complete own property, as `[[GetOwnProperty]]` reports it.
#[derive(Clone, Debug, PartialEq)]
pub enum CompleteOrdinaryPropertyDescriptor {
    Data {
        value: Value,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    },
    Accessor {
        get: Option<CallableRef>,
        set: Option<CallableRef>,
        enumerable: bool,
        configurable: bool,
    },
}

impl CompleteOrdinaryPropertyDescriptor {
    pub const fn enumerable(&self) -> bool {
        match self {
            Self::Data { enumerable, .. } | Self::Accessor { enumerable, .. } => *enumerable,
        }
    }

    pub const fn configurable(&self) -> bool {
        match self {
            Self::Data { configurable, .. } | Self::Accessor { configurable, .. } => *configurable,
        }
    }
}

/// The well-known symbols.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WellKnownSymbol {
    ToPrimitive,
    Iterator,
    Match,
    MatchAll,
    Replace,
    Search,
    Split,
    ToStringTag,
    IsConcatSpreadable,
    HasInstance,
    Species,
    Unscopables,
    AsyncIterator,
}

impl WellKnownSymbol {
    pub const ALL: [Self; 13] = [
        Self::ToPrimitive,
        Self::Iterator,
        Self::Match,
        Self::MatchAll,
        Self::Replace,
        Self::Search,
        Self::Split,
        Self::ToStringTag,
        Self::IsConcatSpreadable,
        Self::HasInstance,
        Self::Species,
        Self::Unscopables,
        Self::AsyncIterator,
    ];

    pub const fn description(self) -> &'static str {
        match self {
            Self::ToPrimitive => "Symbol.toPrimitive",
            Self::Iterator => "Symbol.iterator",
            Self::Match => "Symbol.match",
            Self::MatchAll => "Symbol.matchAll",
            Self::Replace => "Symbol.replace",
            Self::Search => "Symbol.search",
            Self::Split => "Symbol.split",
            Self::ToStringTag => "Symbol.toStringTag",
            Self::IsConcatSpreadable => "Symbol.isConcatSpreadable",
            Self::HasInstance => "Symbol.hasInstance",
            Self::Species => "Symbol.species",
            Self::Unscopables => "Symbol.unscopables",
            Self::AsyncIterator => "Symbol.asyncIterator",
        }
    }

    /// The property name on `Symbol` (`"iterator"`).
    pub fn name(self) -> &'static str {
        &self.description()["Symbol.".len()..]
    }
}
