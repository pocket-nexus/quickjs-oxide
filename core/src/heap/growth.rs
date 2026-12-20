//! Capacity changes for the out-of-line storage of live records. Plan the
//! whole operation before its safepoint, then reserve before writing values.

use alloc::vec::Vec;

use super::HeapError;

#[derive(Clone, Copy)]
pub(crate) struct Growth {
    target: usize,
    pub(crate) bytes: usize,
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
