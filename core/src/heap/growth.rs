//! Capacity changes for the out-of-line storage of live records. Plan the
//! whole operation before its safepoint, then reserve before writing values.

use alloc::vec::Vec;
use core::hash::Hash;

use super::HeapError;
use super::hash::FxHashMap;

/// The payload and its two pointer-sized reference counts in the
/// allocation shared by Rc/Weak or Arc/Weak. Include alignment padding.
pub(super) const fn shared_storage<T>() -> usize {
    size_of::<(usize, usize, T)>()
}

#[derive(Clone, Copy)]
pub(crate) struct Growth {
    target: usize,
    pub(crate) bytes: usize,
}

/// A hash table's usable capacity can change on deletion and says nothing
/// about the size of the control array. Ask hashbrown for the actual layout
/// of a replacement. Keep the old buckets intact until the check succeeds.
pub(crate) struct MapGrowth<K, V> {
    replacement: Option<FxHashMap<K, V>>,
    pub(crate) bytes: usize,
}

impl<K: Hash + Eq, V> MapGrowth<K, V> {
    pub(crate) fn for_insert(map: &FxHashMap<K, V>) -> Result<Self, HeapError> {
        Self::for_more(map, 1)
    }

    pub(crate) fn for_more(map: &FxHashMap<K, V>, additional: usize) -> Result<Self, HeapError> {
        if additional <= map.capacity() - map.len() {
            return Ok(Self {
                replacement: None,
                bytes: 0,
            });
        }
        let mut next = FxHashMap::default();
        next.try_reserve(map.len() + additional)
            .map_err(|_| HeapError::OutOfMemory)?;
        let bytes = next.allocation_size().saturating_sub(map.allocation_size());
        Ok(Self {
            replacement: Some(next),
            bytes,
        })
    }

    pub(crate) fn apply(self, map: &mut FxHashMap<K, V>) {
        if let Some(mut next) = self.replacement {
            next.extend(map.drain());
            *map = next;
        }
    }
}

impl Growth {
    /// Like a Vec push, with an explicit target so the check and the
    /// reservation agree even for a partially full vector or a batch.
    pub(crate) fn for_len<T>(items: &Vec<T>, len: usize) -> Self {
        let capacity = items.capacity();
        let target = if len > capacity {
            len.max(4).max(capacity.saturating_mul(2))
        } else {
            capacity
        };
        Self {
            target,
            bytes: (target - capacity).saturating_mul(size_of::<T>()),
        }
    }

    pub(crate) fn reserve<T>(self, items: &mut Vec<T>) -> Result<(), HeapError> {
        if self.target > items.capacity() {
            items
                .try_reserve_exact(self.target - items.len())
                .map_err(|_| HeapError::OutOfMemory)?;
            debug_assert_eq!(items.capacity(), self.target);
        }
        Ok(())
    }
}
