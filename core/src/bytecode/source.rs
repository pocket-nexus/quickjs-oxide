//! Immutable shared source text for functions compiled from the same script
//! or module, with per-function byte ranges and on-demand detachment.
//!
//! Functions keep WTF-8 / raw source bytes for `Function.prototype.toString`.
//! Sharing one immutable [`SharedSource`] across sibling and nested functions
//! avoids copying overlapping parent/child source ranges during lowering while
//! keeping byte-for-byte fidelity (including lone surrogates and invalid byte
//! sequences). A surviving small closure can detach into an independent
//! [`FunctionSource::owned`] copy so an enclosing large script buffer can be
//! reclaimed.

use alloc::boxed::Box;
use alloc::collections::TryReserveError;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Deref;

/// Allocation overhead of one [`SharedSource`] control block (`Rc<Box<[u8]>>`):
/// two pointer-sized reference counts plus the fat `Box<[u8]>` payload.
pub const SHARED_SOURCE_OVERHEAD: usize = size_of::<(usize, usize, Box<[u8]>)>();

/// Shared immutable source bytes backing one or more [`super::CodeUnit`]s.
///
/// Wraps `Rc<Box<[u8]>>` rather than `Rc<[u8]>` so an existing `Box<[u8]>`
/// (such as the compiler's `SourceText`) moves in without copying its bytes,
/// and each [`FunctionSource`] holds a thin pointer plus `start`/`end` offsets.
#[derive(Clone, Debug)]
pub struct SharedSource(Rc<Box<[u8]>>);

impl SharedSource {
    /// Moves `bytes` into a shared source buffer without copying the bytes.
    pub fn new(bytes: Box<[u8]>) -> Self {
        Self(Rc::new(bytes))
    }

    /// Fallibly copies `bytes` into a new shared source buffer.
    pub fn try_from_slice(bytes: &[u8]) -> Result<Self, TryReserveError> {
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len())?;
        copy.extend_from_slice(bytes);
        Ok(Self::new(copy.into_boxed_slice()))
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Stable identity of this backing allocation, for deduplicated accounting.
    #[inline]
    pub fn id(&self) -> usize {
        Rc::as_ptr(&self.0) as usize
    }

    /// Whether `self` and `other` share the same backing allocation.
    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Bytes held by this backing allocation (payload plus `Rc` header).
    #[inline]
    pub fn allocation_bytes(&self) -> usize {
        self.len().saturating_add(SHARED_SOURCE_OVERHEAD)
    }

    /// Creates a validated slice `start..end` of this shared source.
    ///
    /// Returns `None` if `start > end` or `end as usize > self.len()`.
    #[inline]
    pub fn slice(&self, start: u32, end: u32) -> Option<FunctionSource> {
        if start > end || end as usize > self.len() {
            return None;
        }
        Some(FunctionSource(SourceRepr::Shared {
            source: self.clone(),
            start,
            end,
        }))
    }
}

impl Deref for SharedSource {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsRef<[u8]> for SharedSource {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl PartialEq for SharedSource {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other) || self.as_bytes() == other.as_bytes()
    }
}

impl Eq for SharedSource {}

#[derive(Clone, Debug)]
enum SourceRepr {
    Owned(Box<[u8]>),
    Shared {
        source: SharedSource,
        start: u32,
        end: u32,
    },
}

/// Source text attached to a compiled function for `Function.prototype.toString`.
///
/// Either an independent owned byte slice or a validated half-open byte range
/// into a [`SharedSource`].
#[derive(Clone)]
pub struct FunctionSource(SourceRepr);

const _: () = assert!(size_of::<Option<FunctionSource>>() <= 2 * size_of::<usize>() + 8);

impl FunctionSource {
    /// Creates an independently owned function source.
    #[inline]
    pub fn owned(bytes: Box<[u8]>) -> Self {
        Self(SourceRepr::Owned(bytes))
    }

    /// Fallibly copies `bytes` into an independently owned function source.
    pub fn try_owned(bytes: &[u8]) -> Result<Self, TryReserveError> {
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len())?;
        copy.extend_from_slice(bytes);
        Ok(Self::owned(copy.into_boxed_slice()))
    }

    /// Creates a shared slice `start..end` of `source`, returning `None` if the
    /// range is out of bounds.
    #[inline]
    pub fn shared(source: SharedSource, start: u32, end: u32) -> Option<Self> {
        if start > end || end as usize > source.len() {
            return None;
        }
        Some(Self(SourceRepr::Shared { source, start, end }))
    }

    /// The exact raw / WTF-8 bytes of this function's source.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            SourceRepr::Owned(bytes) => bytes,
            SourceRepr::Shared { source, start, end } => {
                &source.as_bytes()[*start as usize..*end as usize]
            }
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            SourceRepr::Owned(bytes) => bytes.len(),
            SourceRepr::Shared { start, end, .. } => (*end - *start) as usize,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_shared(&self) -> bool {
        matches!(self.0, SourceRepr::Shared { .. })
    }

    /// The underlying shared buffer, if this slice is shared.
    #[inline]
    pub fn shared_source(&self) -> Option<&SharedSource> {
        match &self.0 {
            SourceRepr::Owned(_) => None,
            SourceRepr::Shared { source, .. } => Some(source),
        }
    }

    /// The `(start, end)` byte range inside [`Self::shared_source`], if shared.
    #[inline]
    pub fn shared_range(&self) -> Option<(u32, u32)> {
        match &self.0 {
            SourceRepr::Owned(_) => None,
            SourceRepr::Shared { start, end, .. } => Some((*start, *end)),
        }
    }

    /// Bytes owned exclusively by this [`FunctionSource`]. Shared backing
    /// buffers are accounted once by their owning store rather than per unit.
    #[inline]
    pub(crate) fn owned_bytes(&self) -> usize {
        match &self.0 {
            SourceRepr::Owned(bytes) => bytes.len(),
            SourceRepr::Shared { .. } => 0,
        }
    }

    /// Detaches a shared slice into an independently owned copy, releasing the
    /// reference to the shared backing buffer. Returns `Ok(true)` if detached,
    /// `Ok(false)` if already owned.
    pub fn try_detach(&mut self) -> Result<bool, TryReserveError> {
        if !self.is_shared() {
            return Ok(false);
        }
        let owned = Self::try_owned(self.as_bytes())?;
        *self = owned;
        Ok(true)
    }
}

impl Deref for FunctionSource {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsRef<[u8]> for FunctionSource {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl From<Box<[u8]>> for FunctionSource {
    #[inline]
    fn from(bytes: Box<[u8]>) -> Self {
        Self::owned(bytes)
    }
}

impl From<Vec<u8>> for FunctionSource {
    #[inline]
    fn from(bytes: Vec<u8>) -> Self {
        Self::owned(bytes.into_boxed_slice())
    }
}

impl From<&[u8]> for FunctionSource {
    #[inline]
    fn from(bytes: &[u8]) -> Self {
        Self::owned(Box::from(bytes))
    }
}

impl PartialEq for FunctionSource {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for FunctionSource {}

impl fmt::Debug for FunctionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            SourceRepr::Owned(bytes) => f.debug_tuple("Owned").field(bytes).finish(),
            SourceRepr::Shared { source, start, end } => f
                .debug_struct("Shared")
                .field("id", &source.id())
                .field("start", start)
                .field("end", end)
                .field("backing_len", &source.len())
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;

    #[test]
    fn shared_source_slices_validate_bounds_and_detach_cleanly() {
        let backing = SharedSource::new(Box::from(*b"function a(){function b(){}}"));
        assert_eq!(backing.len(), 28);
        assert_eq!(backing.allocation_bytes(), 28 + SHARED_SOURCE_OVERHEAD);
        assert!(backing.slice(10, 5).is_none());
        assert!(backing.slice(0, 29).is_none());

        let outer = backing.slice(0, 28).unwrap();
        let mut inner = backing.slice(13, 27).unwrap();
        assert!(outer.is_shared());
        assert!(inner.is_shared());
        assert_eq!(outer.owned_bytes(), 0);
        assert_eq!(inner.owned_bytes(), 0);
        assert_eq!(outer.as_bytes(), b"function a(){function b(){}}");
        assert_eq!(inner.as_bytes(), b"function b(){}");
        assert_eq!(inner.shared_range(), Some((13, 27)));
        assert!(
            outer
                .shared_source()
                .unwrap()
                .ptr_eq(inner.shared_source().unwrap())
        );

        let owned = FunctionSource::owned(Box::from(*b"function b(){}"));
        assert_eq!(inner, owned);
        assert!(!owned.is_shared());
        assert_eq!(owned.owned_bytes(), 14);

        assert_eq!(inner.try_detach(), Ok(true));
        assert!(!inner.is_shared());
        assert!(inner.shared_source().is_none());
        assert_eq!(inner.owned_bytes(), 14);
        assert_eq!(inner.as_bytes(), b"function b(){}");
        assert_eq!(inner, owned);
        assert_eq!(inner.try_detach(), Ok(false));
    }
}
