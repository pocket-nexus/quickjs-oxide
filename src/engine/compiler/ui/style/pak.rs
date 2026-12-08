//! PocketJS `.pak` (`DCPK` v1) asset pack reader, writer, and `ui:styles` patcher.
//!
//! Byte-for-byte compatible with PocketJS `framework/compiler/pak.ts` and
//! `tools/compile_oxide_styles.ts`.

use std::collections::BTreeSet;
use std::fmt;

use super::dcst::{StyleTableError, decode_style_table};
use super::spec::{StyleRecord, prop};

pub const PAK_MAGIC: u32 = 0x4b50_4344; // "DCPK" LE
pub const PAK_VERSION: u16 = 1;
pub const PAK_HEADER_SIZE: usize = 32;
pub const PAK_ENTRY_SIZE: usize = 24;
pub const PAK_ALIGN: usize = 16;
pub const PAK_FNV1A_OFFSET_BASIS: u32 = 0x811c_9dc5;
pub const PAK_FNV1A_PRIME: u32 = 0x0100_0193;

/// Standard PocketJS `.pak` entry key for `DCST` `styles.bin`.
pub const KEY_STYLES: &str = "ui:styles";
/// Prefix of baked font atlas keys (`ui:font.<slot>`).
pub const KEY_FONT_PREFIX: &str = "ui:font.";

/// Advisory element type codes for `.pak` entries (`spec.ts` `PAK_DTYPE`).
pub mod dtype {
    pub const U8: u8 = 0;
    pub const I8: u8 = 1;
    pub const U16: u8 = 2;
    pub const I16: u8 = 3;
    pub const U32: u8 = 4;
    pub const I32: u8 = 5;
    pub const F32: u8 = 6;
    pub const F64: u8 = 7;
}

/// One named blob inside a `.pak` archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PakBlob {
    pub key: String,
    pub dtype: u8,
    pub data: Vec<u8>,
}

/// Errors produced when reading, writing, or patching a `.pak` archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PakError {
    Truncated,
    BadMagic(u32),
    UnsupportedVersion(u16),
    BadUtf8Key,
    DuplicateKey(String),
    KeyTooLong(String),
    Overflow,
    MissingFontSlot { slot: u32, available: Vec<u32> },
    InvalidStyleTable(StyleTableError),
}

impl fmt::Display for PakError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("pak: truncated buffer"),
            Self::BadMagic(m) => write!(f, "pak: bad magic 0x{m:08x} (expected 0x{PAK_MAGIC:08x})"),
            Self::UnsupportedVersion(v) => {
                write!(f, "pak: unsupported version {v} (expected {PAK_VERSION})")
            }
            Self::BadUtf8Key => f.write_str("pak: entry key is not valid UTF-8"),
            Self::DuplicateKey(k) => write!(f, "pak: duplicate key {k}"),
            Self::KeyTooLong(k) => write!(f, "pak: key `{k}` exceeds u16 byte length"),
            Self::Overflow => f.write_str("pak: archive size exceeds u32"),
            Self::MissingFontSlot { slot, available } => write!(
                f,
                "pak: style requires font slot {slot}, which is not baked in this .pak (available slots: {available:?})"
            ),
            Self::InvalidStyleTable(e) => write!(f, "pak: invalid DCST style table: {e}"),
        }
    }
}

impl std::error::Error for PakError {}

impl From<StyleTableError> for PakError {
    fn from(e: StyleTableError) -> Self {
        Self::InvalidStyleTable(e)
    }
}

/// FNV-1a 32-bit hash over UTF-16 code units, matching `fnv1a(s)` in `pak.ts`.
pub fn fnv1a(s: &str) -> u32 {
    let mut h = PAK_FNV1A_OFFSET_BASIS;
    for unit in s.encode_utf16() {
        h ^= u32::from(unit);
        h = h.wrapping_mul(PAK_FNV1A_PRIME);
    }
    h
}

#[inline]
fn align_up(n: usize) -> Result<usize, PakError> {
    n.checked_add(PAK_ALIGN - 1)
        .map(|v| v & !(PAK_ALIGN - 1))
        .ok_or(PakError::Overflow)
}

fn cmp_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Pack `blobs_in` into `.pak` (`DCPK` v1) bytes.
///
/// Entries are sorted by key (UTF-16 code-unit order) and each blob payload is 16-byte aligned,
/// matching PocketJS `pack(blobs)` byte-for-byte.
pub fn pack_pak(blobs_in: &[PakBlob]) -> Result<Vec<u8>, PakError> {
    let mut blobs: Vec<&PakBlob> = blobs_in.iter().collect();
    blobs.sort_by(|a, b| cmp_utf16(&a.key, &b.key));

    for pair in blobs.windows(2) {
        if pair[0].key == pair[1].key {
            return Err(PakError::DuplicateKey(pair[0].key.clone()));
        }
    }

    let dir_offset = PAK_HEADER_SIZE;
    let dir_bytes = blobs
        .len()
        .checked_mul(PAK_ENTRY_SIZE)
        .ok_or(PakError::Overflow)?;
    let names_offset = dir_offset
        .checked_add(dir_bytes)
        .ok_or(PakError::Overflow)?;

    let mut name_cursor = 0usize;
    let mut name_offsets = Vec::with_capacity(blobs.len());
    for b in &blobs {
        if b.key.len() > 0xffff {
            return Err(PakError::KeyTooLong(b.key.clone()));
        }
        name_offsets.push(name_cursor);
        name_cursor = name_cursor
            .checked_add(b.key.len())
            .ok_or(PakError::Overflow)?;
    }

    let blobs_offset = align_up(
        names_offset
            .checked_add(name_cursor)
            .ok_or(PakError::Overflow)?,
    )?;

    let mut blob_cursor = blobs_offset;
    let mut blob_offsets = Vec::with_capacity(blobs.len());
    for b in &blobs {
        blob_offsets.push(blob_cursor);
        let padded = align_up(b.data.len())?;
        blob_cursor = blob_cursor.checked_add(padded).ok_or(PakError::Overflow)?;
    }

    let total_size_u32 = u32::try_from(blob_cursor).map_err(|_| PakError::Overflow)?;
    let entry_count_u32 = u32::try_from(blobs.len()).map_err(|_| PakError::Overflow)?;

    let mut out = vec![0u8; blob_cursor];
    out[0..4].copy_from_slice(&PAK_MAGIC.to_le_bytes());
    out[4..6].copy_from_slice(&PAK_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&0u16.to_le_bytes()); // flags
    out[8..12].copy_from_slice(&entry_count_u32.to_le_bytes());
    out[12..16].copy_from_slice(&(dir_offset as u32).to_le_bytes());
    out[16..20].copy_from_slice(&(names_offset as u32).to_le_bytes());
    out[20..24].copy_from_slice(&(blobs_offset as u32).to_le_bytes());
    out[24..28].copy_from_slice(&total_size_u32.to_le_bytes());
    out[28..32].copy_from_slice(&0u32.to_le_bytes()); // reserved

    for (i, b) in blobs.iter().enumerate() {
        let e = dir_offset + i * PAK_ENTRY_SIZE;
        let key_bytes = b.key.as_bytes();
        out[e..e + 4].copy_from_slice(&fnv1a(&b.key).to_le_bytes());
        out[e + 4..e + 8].copy_from_slice(&(blob_offsets[i] as u32).to_le_bytes());
        out[e + 8..e + 12].copy_from_slice(&(b.data.len() as u32).to_le_bytes());
        out[e + 12..e + 16].copy_from_slice(&(name_offsets[i] as u32).to_le_bytes());
        out[e + 16..e + 18].copy_from_slice(&(key_bytes.len() as u16).to_le_bytes());
        out[e + 18] = b.dtype;
        out[e + 19] = 0;
        out[e + 20..e + 24].copy_from_slice(&0u32.to_le_bytes());

        let name_dst = names_offset + name_offsets[i];
        out[name_dst..name_dst + key_bytes.len()].copy_from_slice(key_bytes);

        let blob_dst = blob_offsets[i];
        out[blob_dst..blob_dst + b.data.len()].copy_from_slice(&b.data);
    }

    Ok(out)
}

#[inline]
fn rd_u16(bytes: &[u8], off: usize) -> Result<u16, PakError> {
    let s = bytes.get(off..off + 2).ok_or(PakError::Truncated)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn rd_u32(bytes: &[u8], off: usize) -> Result<u32, PakError> {
    let s = bytes.get(off..off + 4).ok_or(PakError::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Unpack `.pak` (`DCPK` v1) bytes into [`PakBlob`] entries.
pub fn unpack_pak(bytes: &[u8]) -> Result<Vec<PakBlob>, PakError> {
    if bytes.len() < PAK_HEADER_SIZE {
        return Err(PakError::Truncated);
    }
    let magic = rd_u32(bytes, 0)?;
    if magic != PAK_MAGIC {
        return Err(PakError::BadMagic(magic));
    }
    let version = rd_u16(bytes, 4)?;
    if version != PAK_VERSION {
        return Err(PakError::UnsupportedVersion(version));
    }
    let entry_count = rd_u32(bytes, 8)? as usize;
    let dir_off = rd_u32(bytes, 12)? as usize;
    let names_off = rd_u32(bytes, 16)? as usize;
    let file_size = rd_u32(bytes, 24)? as usize;
    if file_size > bytes.len() {
        return Err(PakError::Truncated);
    }

    let mut blobs = Vec::with_capacity(entry_count);
    for i in 0..entry_count {
        let e = dir_off
            .checked_add(i.checked_mul(PAK_ENTRY_SIZE).ok_or(PakError::Truncated)?)
            .ok_or(PakError::Truncated)?;
        if e.checked_add(PAK_ENTRY_SIZE)
            .is_none_or(|end| end > bytes.len())
        {
            return Err(PakError::Truncated);
        }
        let blob_off = rd_u32(bytes, e + 4)? as usize;
        let byte_len = rd_u32(bytes, e + 8)? as usize;
        let name_off = rd_u32(bytes, e + 12)? as usize;
        let name_len = usize::from(rd_u16(bytes, e + 16)?);
        let dtype = bytes[e + 18];

        let name_start = names_off.checked_add(name_off).ok_or(PakError::Truncated)?;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or(PakError::Truncated)?;
        let raw_name = bytes.get(name_start..name_end).ok_or(PakError::Truncated)?;
        let key = std::str::from_utf8(raw_name)
            .map_err(|_| PakError::BadUtf8Key)?
            .to_owned();

        let blob_end = blob_off.checked_add(byte_len).ok_or(PakError::Truncated)?;
        let data = bytes
            .get(blob_off..blob_end)
            .ok_or(PakError::Truncated)?
            .to_vec();

        blobs.push(PakBlob { key, dtype, data });
    }
    Ok(blobs)
}

/// Extract all baked font slot numbers (`ui:font.<N>`) present in `blobs`.
pub fn baked_font_slots(blobs: &[PakBlob]) -> BTreeSet<u32> {
    let mut slots = BTreeSet::new();
    for blob in blobs {
        if let Some(num_str) = blob.key.strip_prefix(KEY_FONT_PREFIX)
            && !num_str.is_empty()
            && num_str.bytes().all(|b| b.is_ascii_digit())
            && let Ok(slot) = num_str.parse::<u32>()
        {
            slots.insert(slot);
        }
    }
    slots
}

/// Collect all font slots explicitly referenced via `prop::FONT_SLOT` across `records`.
pub fn explicit_font_slots(records: &[StyleRecord]) -> Vec<u32> {
    let mut slots = BTreeSet::new();
    for rec in records {
        for v in [&rec.base, &rec.focus, &rec.active, &rec.hover] {
            for p in v {
                if p.prop == prop::FONT_SLOT {
                    slots.insert(p.value);
                }
            }
        }
    }
    slots.into_iter().collect()
}

/// Patch or insert `ui:styles` inside `pak_bytes`, verifying `required_font_slots` against any
/// `ui:font.<N>` entries present in the `.pak` (matching `tools/compile_oxide_styles.ts`).
pub fn patch_pak_styles(
    pak_bytes: &[u8],
    styles_bin: &[u8],
    required_font_slots: &[u32],
) -> Result<Vec<u8>, PakError> {
    let mut blobs = unpack_pak(pak_bytes)?;
    let available = baked_font_slots(&blobs);
    if !available.is_empty() {
        let avail_vec: Vec<u32> = available.iter().copied().collect();
        for &slot in required_font_slots {
            if !available.contains(&slot) {
                return Err(PakError::MissingFontSlot {
                    slot,
                    available: avail_vec,
                });
            }
        }
    }

    if let Some(existing) = blobs.iter_mut().find(|b| b.key == KEY_STYLES) {
        existing.data = styles_bin.to_vec();
    } else {
        blobs.push(PakBlob {
            key: KEY_STYLES.to_owned(),
            dtype: dtype::U8,
            data: styles_bin.to_vec(),
        });
    }

    pack_pak(&blobs)
}

/// Decode `styles_bin` to verify its `DCST` integrity and extract its explicitly referenced
/// `prop::FONT_SLOT`s, then replace/insert `ui:styles` in `pak_bytes`.
pub fn patch_pak_with_dcst(pak_bytes: &[u8], styles_bin: &[u8]) -> Result<Vec<u8>, PakError> {
    let decoded = decode_style_table(styles_bin)?;
    let required = explicit_font_slots(&decoded.styles);
    patch_pak_styles(pak_bytes, styles_bin, &required)
}
