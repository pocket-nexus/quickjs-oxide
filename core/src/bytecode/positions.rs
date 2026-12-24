//! Compact source-position tables for [`CodeUnit`](super::CodeUnit).
//!
//! Each entry maps an instruction index (`pc`) to a one-based `(line, column)`
//! that holds from `pc` until the next entry. Entries are strictly increasing
//! in `pc`.
//!
//! # Layout
//!
//! Tables encode into a single canonical byte sequence shared by both inline
//! and heap storage:
//!
//! - **Empty**: `0` bytes (stored inline, no heap allocation).
//! - **Small** (`1..=64` entries): byte 0 is `count - 1` (`0x00..=0x3F`),
//!   followed by LEB128 `(pc0, line0, column0)` and `count - 1` delta records.
//!   Tables whose encoded form fits in 22 bytes (~81% of compiled JavaScript
//!   functions) live inline inside [`SourcePositions`] without allocating.
//! - **Checkpointed** (`> 64` entries): 8-byte header (`[0x80, 0, 0, 0]` plus
//!   little-endian `count: u32`), followed by `((count - 1) / 64) + 1`
//!   16-byte absolute checkpoints (`pc`, `line`, `column`, `stream_offset` in
//!   little-endian `u32`), followed by the delta stream for the non-checkpoint
//!   entries of each block. Lookup binary-searches the checkpoints and decodes
//!   at most 63 delta steps forward within the matching block.
//!
//! # Delta encoding
//!
//! Between consecutive entries `(prev_pc, prev_line, prev_col)` and
//! `(pc, line, col)` with `d_pc = pc - prev_pc >= 1`:
//!
//! - `0x00..=0x7F` (1 B): `d_line == 0`, `d_pc` in `1..=4`, `d_col` in `1..=32`.
//! - `0x80..=0xBF` (1 B): `d_line == 1`, `d_pc` in `1..=2`, absolute `col` in `1..=32`.
//! - `0xC0..=0xCF` (2 B): `d_line == 0`, `d_pc` in `1..=16`, `d_col` in `-128..=127` (`i8`).
//! - `0xD0..=0xDF` (2 B): `d_line == 1`, `d_pc` in `1..=16`, absolute `col` in `0..=255` (`u8`).
//! - `0xE0..=0xEF` (2 B): `d_line` in `2..=5`, `d_pc` in `1..=4`, absolute `col` in `0..=255` (`u8`).
//! - `0xF1..=0xFF` (1 B): `d_line == 0`, `d_pc == 1`, `d_col` in `-15..=-1`.
//! - `0xF0` (escape): `var_u32(d_pc - 1)`, `zigzag(d_line)`, and either
//!   `zigzag(d_col)` (when `d_line == 0`) or `var_u32(col)` (when `d_line != 0`).

use alloc::{boxed::Box, vec::Vec};
use core::{fmt, iter::FusedIterator};

/// Entries per checkpoint block in tables with more than one block.
pub const CHECKPOINT_INTERVAL: usize = 64;

/// Maximum encoded bytes stored inline inside [`SourcePositions`].
/// Keeps `size_of::<SourcePositions>() == 24` alongside `Box<[u8]>`.
const INLINE_CAPACITY: usize = 22;

const LARGE_TAG: u8 = 0x80;
const LARGE_HEADER_BYTES: usize = 8;
const CHECKPOINT_BYTES: usize = 16;

const _: () = assert!(CHECKPOINT_INTERVAL <= LARGE_TAG as usize);

/// A one-based source line and column, from instruction `pc` on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourcePosition {
    pub pc: u32,
    pub line: u32,
    pub column: u32,
}

/// Errors returned while constructing a [`SourcePositions`] table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PositionTableError {
    /// An entry's `pc` is not strictly greater than the previous entry's `pc`.
    NotStrictlyIncreasing,
    /// The encoded table exceeded the 32-bit count or stream-offset limit.
    TooLarge,
    /// Heap allocation failed while building the table.
    OutOfMemory,
}

impl fmt::Display for PositionTableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotStrictlyIncreasing => {
                f.write_str("source position table entries must have strictly increasing pc")
            }
            Self::TooLarge => f.write_str("source position table exceeds 32-bit encoding limit"),
            Self::OutOfMemory => f.write_str("out of memory building source position table"),
        }
    }
}

impl core::error::Error for PositionTableError {}

/// Compact, immutable source-position table sorted strictly by `pc`.
#[derive(Clone)]
pub struct SourcePositions {
    repr: Repr,
}

#[derive(Clone)]
enum Repr {
    Inline {
        len: u8,
        bytes: [u8; INLINE_CAPACITY],
    },
    Heap(Box<[u8]>),
}

const _: () = assert!(size_of::<SourcePositions>() == 24);

impl Default for SourcePositions {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl PartialEq for SourcePositions {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for SourcePositions {}

impl fmt::Debug for SourcePositions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl SourcePositions {
    /// An empty position table (no heap allocation).
    #[inline]
    pub const fn empty() -> Self {
        Self {
            repr: Repr::Inline {
                len: 0,
                bytes: [0; INLINE_CAPACITY],
            },
        }
    }

    /// Builds a compact table from strictly `pc`-sorted entries.
    pub fn try_from_entries(entries: &[SourcePosition]) -> Result<Self, PositionTableError> {
        let mut builder = SourcePositionsBuilder::new();
        for &entry in entries {
            builder.try_push(entry)?;
        }
        builder.try_finish()
    }

    /// Builds a compact table from an iterator of strictly `pc`-sorted entries.
    pub fn try_from_iter(
        entries: impl IntoIterator<Item = SourcePosition>,
    ) -> Result<Self, PositionTableError> {
        let mut builder = SourcePositionsBuilder::new();
        for entry in entries {
            builder.try_push(entry)?;
        }
        builder.try_finish()
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match &self.repr {
            Repr::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Repr::Heap(bytes) => bytes,
        }
    }

    /// Whether the table contains no entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_bytes().is_empty()
    }

    /// Number of position entries stored in the table.
    #[inline]
    pub fn len(&self) -> usize {
        let bytes = self.as_bytes();
        if bytes.is_empty() {
            return 0;
        }
        let tag = bytes[0];
        if tag < LARGE_TAG {
            usize::from(tag) + 1
        } else {
            u32_at(bytes, 4) as usize
        }
    }

    /// Total encoded bytes of this table, whether stored inline or on the heap.
    #[inline]
    pub fn encoded_bytes(&self) -> usize {
        self.as_bytes().len()
    }

    /// Out-of-line heap bytes owned by this table (`0` when empty or inline).
    #[inline]
    pub fn heap_bytes(&self) -> usize {
        match &self.repr {
            Repr::Inline { .. } => 0,
            Repr::Heap(bytes) => bytes.len(),
        }
    }

    /// Number of absolute checkpoints stored (`0` for empty or small tables).
    #[inline]
    pub fn checkpoint_count(&self) -> usize {
        let bytes = self.as_bytes();
        if bytes.is_empty() || bytes[0] < LARGE_TAG {
            0
        } else {
            checkpoint_count_for(u32_at(bytes, 4) as usize)
        }
    }

    /// The line and column of the last entry at or before `pc`.
    pub fn position(&self, target_pc: u32) -> Option<(u32, u32)> {
        let bytes = self.as_bytes();
        if bytes.is_empty() {
            return None;
        }
        if bytes[0] < LARGE_TAG {
            let mut idx = 1;
            let pc = read_var_u32(bytes, &mut idx);
            let line = read_var_u32(bytes, &mut idx);
            let col = read_var_u32(bytes, &mut idx);
            if target_pc < pc {
                return None;
            }
            if pc == target_pc {
                return Some((line, col));
            }
            return Some(scan_block(
                bytes,
                idx,
                bytes.len(),
                target_pc,
                pc,
                line,
                col,
            ));
        }

        let count = u32_at(bytes, 4) as usize;
        let num_cp = checkpoint_count_for(count);
        let first_pc = u32_at(bytes, LARGE_HEADER_BYTES);
        if target_pc < first_pc {
            return None;
        }

        let mut lo = 0usize;
        let mut hi = num_cp;
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if u32_at(bytes, LARGE_HEADER_BYTES + mid * CHECKPOINT_BYTES) <= target_pc {
                lo = mid;
            } else {
                hi = mid;
            }
        }

        let cp_off = LARGE_HEADER_BYTES + lo * CHECKPOINT_BYTES;
        let pc = u32_at(bytes, cp_off);
        let line = u32_at(bytes, cp_off + 4);
        let col = u32_at(bytes, cp_off + 8);
        if pc == target_pc {
            return Some((line, col));
        }
        let stream_base = LARGE_HEADER_BYTES + num_cp * CHECKPOINT_BYTES;
        let start = stream_base + u32_at(bytes, cp_off + 12) as usize;
        let end = if lo + 1 < num_cp {
            stream_base + u32_at(bytes, cp_off + CHECKPOINT_BYTES + 12) as usize
        } else {
            bytes.len()
        };
        Some(scan_block(bytes, start, end, target_pc, pc, line, col))
    }

    /// The `pc` of the final entry, if any. Runs in bounded `O(CHECKPOINT_INTERVAL)`
    /// time by jumping directly to the last checkpoint on large tables.
    pub fn last_pc(&self) -> Option<u32> {
        let bytes = self.as_bytes();
        if bytes.is_empty() {
            return None;
        }
        let (mut idx, end, mut pc, mut line, mut col) = if bytes[0] < LARGE_TAG {
            let mut idx = 1;
            let pc = read_var_u32(bytes, &mut idx);
            let line = read_var_u32(bytes, &mut idx);
            let col = read_var_u32(bytes, &mut idx);
            (idx, bytes.len(), pc, line, col)
        } else {
            let count = u32_at(bytes, 4) as usize;
            let num_cp = checkpoint_count_for(count);
            let cp_off = LARGE_HEADER_BYTES + (num_cp - 1) * CHECKPOINT_BYTES;
            let pc = u32_at(bytes, cp_off);
            let line = u32_at(bytes, cp_off + 4);
            let col = u32_at(bytes, cp_off + 8);
            let stream_base = LARGE_HEADER_BYTES + num_cp * CHECKPOINT_BYTES;
            let start = stream_base + u32_at(bytes, cp_off + 12) as usize;
            (start, bytes.len(), pc, line, col)
        };
        while idx < end {
            decode_step(bytes, &mut idx, &mut pc, &mut line, &mut col);
        }
        Some(pc)
    }

    /// Iterates every [`SourcePosition`] in ascending `pc` order without allocating.
    pub fn iter(&self) -> SourcePositionsIter<'_> {
        let bytes = self.as_bytes();
        if bytes.is_empty() {
            return SourcePositionsIter {
                bytes,
                remaining: 0,
                kind: IterKind::Empty,
            };
        }
        if bytes[0] < LARGE_TAG {
            let count = usize::from(bytes[0]) + 1;
            SourcePositionsIter {
                bytes,
                remaining: count,
                kind: IterKind::Small {
                    idx: 1,
                    started: false,
                    pc: 0,
                    line: 0,
                    col: 0,
                },
            }
        } else {
            let count = u32_at(bytes, 4) as usize;
            let num_cp = checkpoint_count_for(count);
            SourcePositionsIter {
                bytes,
                remaining: count,
                kind: IterKind::Large {
                    stream_base: LARGE_HEADER_BYTES + num_cp * CHECKPOINT_BYTES,
                    block: 0,
                    in_block: 0,
                    idx: 0,
                    pc: 0,
                    line: 0,
                    col: 0,
                },
            }
        }
    }
}

impl<'a> IntoIterator for &'a SourcePositions {
    type Item = SourcePosition;
    type IntoIter = SourcePositionsIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Streaming iterator over all [`SourcePosition`] entries of a [`SourcePositions`].
pub struct SourcePositionsIter<'a> {
    bytes: &'a [u8],
    remaining: usize,
    kind: IterKind,
}

enum IterKind {
    Empty,
    Small {
        idx: usize,
        started: bool,
        pc: u32,
        line: u32,
        col: u32,
    },
    Large {
        stream_base: usize,
        block: usize,
        in_block: usize,
        idx: usize,
        pc: u32,
        line: u32,
        col: u32,
    },
}

impl Iterator for SourcePositionsIter<'_> {
    type Item = SourcePosition;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        match &mut self.kind {
            IterKind::Empty => unreachable!(),
            IterKind::Small {
                idx,
                started,
                pc,
                line,
                col,
            } => {
                if !*started {
                    *pc = read_var_u32(self.bytes, idx);
                    *line = read_var_u32(self.bytes, idx);
                    *col = read_var_u32(self.bytes, idx);
                    *started = true;
                } else {
                    decode_step(self.bytes, idx, pc, line, col);
                }
                Some(SourcePosition {
                    pc: *pc,
                    line: *line,
                    column: *col,
                })
            }
            IterKind::Large {
                stream_base,
                block,
                in_block,
                idx,
                pc,
                line,
                col,
            } => {
                if *in_block == 0 {
                    let cp_off = LARGE_HEADER_BYTES + *block * CHECKPOINT_BYTES;
                    *pc = u32_at(self.bytes, cp_off);
                    *line = u32_at(self.bytes, cp_off + 4);
                    *col = u32_at(self.bytes, cp_off + 8);
                    *idx = *stream_base + u32_at(self.bytes, cp_off + 12) as usize;
                    *in_block = 1;
                } else {
                    decode_step(self.bytes, idx, pc, line, col);
                    *in_block += 1;
                    if *in_block == CHECKPOINT_INTERVAL {
                        *block += 1;
                        *in_block = 0;
                    }
                }
                Some(SourcePosition {
                    pc: *pc,
                    line: *line,
                    column: *col,
                })
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for SourcePositionsIter<'_> {}
impl FusedIterator for SourcePositionsIter<'_> {}

/// Reusable streaming encoder for [`SourcePositions`].
///
/// Encodes deltas directly as entries arrive so neither compilation nor image
/// decoding materializes a full uncompressed `Vec<SourcePosition>`.
#[derive(Default)]
pub struct SourcePositionsBuilder {
    count: usize,
    first: Option<SourcePosition>,
    last: Option<SourcePosition>,
    checkpoints: Vec<[u32; 4]>,
    stream: Vec<u8>,
}

impl SourcePositionsBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the builder for another unit, keeping its scratch capacity.
    pub fn clear(&mut self) {
        self.count = 0;
        self.first = None;
        self.last = None;
        self.checkpoints.clear();
        self.stream.clear();
    }

    /// Whether no entries have been pushed since creation or the last `clear`.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Number of entries pushed so far.
    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    /// The most recently pushed entry, if any.
    #[inline]
    pub fn last(&self) -> Option<SourcePosition> {
        self.last
    }

    /// Appends one entry, rejecting non-strictly-increasing `pc`, 32-bit
    /// encoding overflow, or allocation failure.
    pub fn try_push(&mut self, entry: SourcePosition) -> Result<(), PositionTableError> {
        if let Some(prev) = self.last {
            if entry.pc <= prev.pc {
                return Err(PositionTableError::NotStrictlyIncreasing);
            }
            if u32::try_from(self.count).is_err() {
                return Err(PositionTableError::TooLarge);
            }
            if self.count == CHECKPOINT_INTERVAL {
                let first = self.first.unwrap();
                let offset =
                    u32::try_from(self.stream.len()).map_err(|_| PositionTableError::TooLarge)?;
                self.checkpoints
                    .try_reserve(2)
                    .map_err(|_| PositionTableError::OutOfMemory)?;
                self.checkpoints
                    .push([first.pc, first.line, first.column, 0]);
                self.checkpoints
                    .push([entry.pc, entry.line, entry.column, offset]);
            } else if self.count > CHECKPOINT_INTERVAL
                && self.count.is_multiple_of(CHECKPOINT_INTERVAL)
            {
                let offset =
                    u32::try_from(self.stream.len()).map_err(|_| PositionTableError::TooLarge)?;
                self.checkpoints
                    .try_reserve(1)
                    .map_err(|_| PositionTableError::OutOfMemory)?;
                self.checkpoints
                    .push([entry.pc, entry.line, entry.column, offset]);
            } else {
                // Worst-case escape record is 1 + 5 + 5 + 5 = 16 bytes.
                self.stream
                    .try_reserve(16)
                    .map_err(|_| PositionTableError::OutOfMemory)?;
                push_step(&mut self.stream, prev, entry);
            }
            self.last = Some(entry);
            self.count += 1;
        } else {
            self.first = Some(entry);
            self.last = Some(entry);
            self.count = 1;
        }
        Ok(())
    }

    /// Finalizes the compact table and clears the builder for reuse.
    pub fn try_finish(&mut self) -> Result<SourcePositions, PositionTableError> {
        let result = self.build_table();
        self.clear();
        result
    }

    fn build_table(&self) -> Result<SourcePositions, PositionTableError> {
        if self.count == 0 {
            return Ok(SourcePositions::empty());
        }
        if self.count <= CHECKPOINT_INTERVAL {
            let first = self.first.unwrap();
            let mut prefix = [0u8; 16];
            let mut prefix_len = 1;
            prefix[0] = (self.count - 1) as u8;
            prefix_len += write_var_u32(&mut prefix[prefix_len..], first.pc);
            prefix_len += write_var_u32(&mut prefix[prefix_len..], first.line);
            prefix_len += write_var_u32(&mut prefix[prefix_len..], first.column);
            let total = prefix_len + self.stream.len();
            if total <= INLINE_CAPACITY {
                let mut bytes = [0u8; INLINE_CAPACITY];
                bytes[..prefix_len].copy_from_slice(&prefix[..prefix_len]);
                bytes[prefix_len..total].copy_from_slice(&self.stream);
                return Ok(SourcePositions {
                    repr: Repr::Inline {
                        len: total as u8,
                        bytes,
                    },
                });
            }
            let mut out = Vec::new();
            out.try_reserve_exact(total)
                .map_err(|_| PositionTableError::OutOfMemory)?;
            out.extend_from_slice(&prefix[..prefix_len]);
            out.extend_from_slice(&self.stream);
            return Ok(SourcePositions {
                repr: Repr::Heap(out.into_boxed_slice()),
            });
        }

        let count_u32 = u32::try_from(self.count).map_err(|_| PositionTableError::TooLarge)?;
        let total = LARGE_HEADER_BYTES
            .checked_add(self.checkpoints.len() * CHECKPOINT_BYTES)
            .and_then(|n| n.checked_add(self.stream.len()))
            .ok_or(PositionTableError::TooLarge)?;
        let mut out = Vec::new();
        out.try_reserve_exact(total)
            .map_err(|_| PositionTableError::OutOfMemory)?;
        out.extend_from_slice(&[LARGE_TAG, 0, 0, 0]);
        out.extend_from_slice(&count_u32.to_le_bytes());
        for cp in &self.checkpoints {
            out.extend_from_slice(&cp[0].to_le_bytes());
            out.extend_from_slice(&cp[1].to_le_bytes());
            out.extend_from_slice(&cp[2].to_le_bytes());
            out.extend_from_slice(&cp[3].to_le_bytes());
        }
        out.extend_from_slice(&self.stream);
        Ok(SourcePositions {
            repr: Repr::Heap(out.into_boxed_slice()),
        })
    }
}

#[inline]
const fn checkpoint_count_for(count: usize) -> usize {
    (count - 1) / CHECKPOINT_INTERVAL + 1
}

#[inline]
fn u32_at(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

#[inline]
fn scan_block(
    bytes: &[u8],
    mut idx: usize,
    end: usize,
    target_pc: u32,
    mut pc: u32,
    mut line: u32,
    mut col: u32,
) -> (u32, u32) {
    while idx < end {
        let (prev_line, prev_col) = (line, col);
        decode_step(bytes, &mut idx, &mut pc, &mut line, &mut col);
        if pc > target_pc {
            return (prev_line, prev_col);
        }
        if pc == target_pc {
            return (line, col);
        }
    }
    (line, col)
}

#[inline]
fn write_var_u32(dst: &mut [u8], mut value: u32) -> usize {
    let mut len = 0;
    while value >= 128 {
        dst[len] = value as u8 | 128;
        value >>= 7;
        len += 1;
    }
    dst[len] = value as u8;
    len + 1
}

#[inline]
fn push_var_u32(out: &mut Vec<u8>, mut value: u32) {
    while value >= 128 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

#[inline]
fn read_var_u32(bytes: &[u8], idx: &mut usize) -> u32 {
    let first = bytes[*idx];
    *idx += 1;
    if first < 128 {
        return u32::from(first);
    }
    let mut value = u32::from(first & 127);
    let mut shift = 7u32;
    loop {
        let byte = bytes[*idx];
        *idx += 1;
        value |= u32::from(byte & 127) << shift;
        if byte < 128 {
            return value;
        }
        shift += 7;
    }
}

#[inline]
const fn zigzag_encode(delta: u32) -> u32 {
    (delta << 1) ^ ((delta as i32 >> 31) as u32)
}

#[inline]
const fn zigzag_decode(value: u32) -> u32 {
    (value >> 1) ^ 0u32.wrapping_sub(value & 1)
}

fn push_step(out: &mut Vec<u8>, prev: SourcePosition, cur: SourcePosition) {
    let d_pc = cur.pc - prev.pc;
    let d_line_u = cur.line.wrapping_sub(prev.line);
    let d_line = d_line_u as i32;
    let d_col_u = cur.column.wrapping_sub(prev.column);
    let d_col = d_col_u as i32;

    if d_line == 0 {
        if d_pc <= 4 && (1..=32).contains(&d_col) {
            out.push((((d_pc - 1) as u8) << 5) | ((d_col - 1) as u8));
            return;
        }
        if d_pc == 1 && (-15..=-1).contains(&d_col) {
            out.push(0xF0 + (-d_col) as u8);
            return;
        }
        if d_pc <= 16 && (-128..=127).contains(&d_col) {
            out.push(0xC0 | ((d_pc - 1) as u8));
            out.push(d_col as i8 as u8);
            return;
        }
    } else if d_line == 1 {
        if d_pc <= 2 && (1..=32).contains(&cur.column) {
            out.push(0x80 | (((d_pc - 1) as u8) << 5) | ((cur.column - 1) as u8));
            return;
        }
        if d_pc <= 16 && cur.column <= 255 {
            out.push(0xD0 | ((d_pc - 1) as u8));
            out.push(cur.column as u8);
            return;
        }
    } else if (2..=5).contains(&d_line) && d_pc <= 4 && cur.column <= 255 {
        out.push(0xE0 | (((d_line - 2) as u8) << 2) | ((d_pc - 1) as u8));
        out.push(cur.column as u8);
        return;
    }

    out.push(0xF0);
    push_var_u32(out, d_pc - 1);
    push_var_u32(out, zigzag_encode(d_line_u));
    if d_line == 0 {
        push_var_u32(out, zigzag_encode(d_col_u));
    } else {
        push_var_u32(out, cur.column);
    }
}

#[inline]
fn decode_step(bytes: &[u8], idx: &mut usize, pc: &mut u32, line: &mut u32, col: &mut u32) {
    let tag = bytes[*idx];
    *idx += 1;
    if tag < 0x80 {
        *pc += u32::from(tag >> 5) + 1;
        *col = col.wrapping_add(u32::from(tag & 0x1F) + 1);
    } else if tag < 0xC0 {
        *pc += u32::from((tag >> 5) & 1) + 1;
        *line = line.wrapping_add(1);
        *col = u32::from(tag & 0x1F) + 1;
    } else if tag < 0xD0 {
        let d_col = bytes[*idx] as i8;
        *idx += 1;
        *pc += u32::from(tag & 0x0F) + 1;
        *col = col.wrapping_add(d_col as i32 as u32);
    } else if tag < 0xE0 {
        let c = bytes[*idx];
        *idx += 1;
        *pc += u32::from(tag & 0x0F) + 1;
        *line = line.wrapping_add(1);
        *col = u32::from(c);
    } else if tag < 0xF0 {
        let c = bytes[*idx];
        *idx += 1;
        *pc += u32::from(tag & 0x03) + 1;
        *line = line.wrapping_add(u32::from((tag >> 2) & 0x03) + 2);
        *col = u32::from(c);
    } else if tag > 0xF0 {
        *pc += 1;
        *col = col.wrapping_sub(u32::from(tag - 0xF0));
    } else {
        let d_pc = read_var_u32(bytes, idx) + 1;
        let d_line = zigzag_decode(read_var_u32(bytes, idx));
        *pc += d_pc;
        *line = line.wrapping_add(d_line);
        if d_line == 0 {
            let d_col = zigzag_decode(read_var_u32(bytes, idx));
            *col = col.wrapping_add(d_col);
        } else {
            *col = read_var_u32(bytes, idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, vec, vec::Vec};

    fn check_exhaustive(entries: &[SourcePosition]) -> SourcePositions {
        let table = SourcePositions::try_from_entries(entries).unwrap();
        assert_eq!(table.len(), entries.len());
        assert_eq!(table.is_empty(), entries.is_empty());
        assert_eq!(table.last_pc(), entries.last().map(|e| e.pc));

        let mut iter = table.iter();
        assert_eq!(iter.len(), entries.len());
        let collected: Vec<_> = iter.by_ref().collect();
        assert_eq!(collected, entries);
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.next(), None);

        // Verify every pc from 0 up to last_pc + 3 (when small) and around every entry.
        let reference = |pc: u32| {
            let after = entries.partition_point(|e| e.pc <= pc);
            entries[..after].last().map(|e| (e.line, e.column))
        };
        if let Some(last) = entries.last() {
            if last.pc < 2000 {
                for pc in 0..=last.pc + 3 {
                    assert_eq!(table.position(pc), reference(pc), "pc={pc}");
                }
            } else {
                assert_eq!(table.position(0), reference(0));
                for e in entries {
                    for pc in [e.pc.saturating_sub(1), e.pc, e.pc.saturating_add(1)] {
                        assert_eq!(table.position(pc), reference(pc), "pc={pc}");
                    }
                }
            }
        } else {
            assert_eq!(table.position(0), None);
            assert_eq!(table.position(u32::MAX), None);
        }

        // Canonical round-trip via builder reuse and equality.
        let rebuilt = SourcePositions::try_from_iter(table.iter()).unwrap();
        assert_eq!(table, rebuilt);
        table
    }

    #[test]
    fn empty_and_small_tables_stay_inline_until_capacity() {
        let empty = check_exhaustive(&[]);
        assert_eq!(empty.encoded_bytes(), 0);
        assert_eq!(empty.heap_bytes(), 0);
        assert_eq!(empty.checkpoint_count(), 0);

        let single = check_exhaustive(&[SourcePosition {
            pc: 0,
            line: 2,
            column: 3,
        }]);
        assert!(single.encoded_bytes() <= INLINE_CAPACITY);
        assert_eq!(single.heap_bytes(), 0);
        assert_eq!(single.checkpoint_count(), 0);

        // Non-zero first pc returns None before first pc.
        let shifted = check_exhaustive(&[
            SourcePosition {
                pc: 5,
                line: 10,
                column: 4,
            },
            SourcePosition {
                pc: 8,
                line: 10,
                column: 12,
            },
        ]);
        assert_eq!(shifted.position(0), None);
        assert_eq!(shifted.position(4), None);
        assert_eq!(shifted.position(5), Some((10, 4)));
        assert_eq!(shifted.position(7), Some((10, 4)));
        assert_eq!(shifted.position(8), Some((10, 12)));
        assert_eq!(shifted.position(99), Some((10, 12)));
    }

    #[test]
    fn checkpoint_boundaries_and_all_delta_tags_round_trip() {
        for count in [
            1,
            2,
            10,
            25,
            CHECKPOINT_INTERVAL - 1,
            CHECKPOINT_INTERVAL,
            CHECKPOINT_INTERVAL + 1,
            CHECKPOINT_INTERVAL * 2 - 1,
            CHECKPOINT_INTERVAL * 2,
            CHECKPOINT_INTERVAL * 2 + 1,
            300,
        ] {
            let mut entries = Vec::with_capacity(count);
            let mut pc = 2u32;
            let mut line = 10u32;
            let mut col = 20u32;
            for i in 0..count {
                entries.push(SourcePosition {
                    pc,
                    line,
                    column: col,
                });
                match i % 9 {
                    // same_line 1B (+col)
                    0 => {
                        pc += 1 + (i as u32 % 4);
                        col += 1 + (i as u32 % 32);
                    }
                    // same_line 1B (-col, d_pc == 1)
                    1 => {
                        pc += 1;
                        col = col.saturating_sub(1 + (i as u32 % 15)).max(1);
                    }
                    // same_line 2B (medium d_pc / negative d_col)
                    2 => {
                        pc += 5 + (i as u32 % 12);
                        col = col.saturating_sub(40).max(1);
                    }
                    // next_line 1B
                    3 => {
                        pc += 1 + (i as u32 % 2);
                        line += 1;
                        col = 1 + (i as u32 % 32);
                    }
                    // next_line 2B
                    4 => {
                        pc += 3 + (i as u32 % 14);
                        line += 1;
                        col = 100 + (i as u32 % 150);
                    }
                    // multi_line 2B
                    5 => {
                        pc += 1 + (i as u32 % 4);
                        line += 2 + (i as u32 % 4);
                        col = 1 + (i as u32 % 250);
                    }
                    // backward line jump (escape)
                    6 => {
                        pc += 2;
                        line = line.saturating_sub(5).max(1);
                        col = 400;
                    }
                    // large same-line jump (escape)
                    7 => {
                        pc += 25;
                        col += 300;
                    }
                    // large multi-line jump (escape)
                    _ => {
                        pc += 2;
                        line += 50;
                        col = 1000;
                    }
                }
            }
            let table = check_exhaustive(&entries);
            if count <= CHECKPOINT_INTERVAL {
                assert_eq!(table.checkpoint_count(), 0);
            } else {
                assert_eq!(
                    table.checkpoint_count(),
                    (count - 1) / CHECKPOINT_INTERVAL + 1
                );
                assert!(table.heap_bytes() > 0);
                assert_eq!(table.heap_bytes(), table.encoded_bytes());
            }
        }
    }

    #[test]
    fn extreme_u32_values_and_wrapping_deltas_round_trip() {
        let entries = [
            SourcePosition {
                pc: 0,
                line: 0,
                column: 0,
            },
            SourcePosition {
                pc: 1,
                line: 0,
                column: u32::MAX,
            },
            SourcePosition {
                pc: 2,
                line: u32::MAX,
                column: 0,
            },
            SourcePosition {
                pc: 3,
                line: 0,
                column: 1,
            },
            SourcePosition {
                pc: 1_000_000,
                line: 500_000,
                column: 500_000,
            },
            SourcePosition {
                pc: u32::MAX - 1,
                line: 1,
                column: u32::MAX,
            },
            SourcePosition {
                pc: u32::MAX,
                line: 1,
                column: 0,
            },
        ];
        let table = check_exhaustive(&entries);
        assert_eq!(table.position(u32::MAX), Some((1, 0)));
        assert_eq!(table.position(u32::MAX - 1), Some((1, u32::MAX)));
        assert_eq!(table.position(u32::MAX - 2), Some((500_000, 500_000)));
    }

    #[test]
    fn rejects_non_increasing_pc_and_reuses_builder() {
        let mut builder = SourcePositionsBuilder::new();
        builder
            .try_push(SourcePosition {
                pc: 4,
                line: 1,
                column: 1,
            })
            .unwrap();
        assert_eq!(
            builder.try_push(SourcePosition {
                pc: 4,
                line: 1,
                column: 2,
            }),
            Err(PositionTableError::NotStrictlyIncreasing)
        );
        assert_eq!(
            builder.try_push(SourcePosition {
                pc: 3,
                line: 1,
                column: 2,
            }),
            Err(PositionTableError::NotStrictlyIncreasing)
        );
        let first = builder.try_finish().unwrap();
        assert_eq!(first.len(), 1);
        assert!(builder.is_empty());

        // Reusing the same builder for a large table then a small table produces canonical output.
        for i in 0..150u32 {
            builder
                .try_push(SourcePosition {
                    pc: i * 2,
                    line: i + 1,
                    column: 1,
                })
                .unwrap();
        }
        let large = builder.try_finish().unwrap();
        assert_eq!(large.len(), 150);
        assert_eq!(large.checkpoint_count(), 3);

        builder
            .try_push(SourcePosition {
                pc: 0,
                line: 7,
                column: 9,
            })
            .unwrap();
        let small = builder.try_finish().unwrap();
        assert_eq!(small.len(), 1);
        assert_eq!(small.heap_bytes(), 0);
        assert_eq!(small.position(0), Some((7, 9)));
        assert_eq!(
            format!("{small:?}"),
            format!(
                "{:?}",
                vec![SourcePosition {
                    pc: 0,
                    line: 7,
                    column: 9
                }]
            )
        );
    }
}
