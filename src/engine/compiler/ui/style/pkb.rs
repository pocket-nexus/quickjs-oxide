//! PocketJS `.pkb` (`PKBD` v1) bundle and `QJBC` v1 bytecode envelope codecs.
//!
//! 100% byte-for-byte compatible with PocketJS `contracts/spec/bundle.ts`,
//! `engine/package/src/{bundle,bytecode}.rs`, and `tools/pack_oxide_pkb.py`.

use std::fmt;

use super::pak::{PakError, patch_pak_with_dcst};

/// `"PKBD"` as a little-endian `u32` (`1145195344`).
pub const BUNDLE_MAGIC: u32 = 0x4442_4b50;
pub const BUNDLE_VERSION: u32 = 1;
pub const BUNDLE_HEADER_SIZE: usize = 64;
pub const BUNDLE_SECTION_SIZE: usize = 16;
pub const BUNDLE_ALIGN: usize = 16;
pub const BUNDLE_FOOTER_SIZE: usize = 8;

/// `"QJBC"` as a little-endian `u32`.
pub const QJBC_MAGIC: u32 = 0x4342_4a51;
pub const QJBC_VERSION: u32 = 1;
pub const QJBC_HEADER_SIZE: usize = 48;
pub const QJBC_FLAGS: u32 = 0;
pub const ENGINE_ABI_BYTES: usize = 32;

const FNV64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV64_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Canonical engine-ABI descriptor label used by `pack_oxide_pkb.py`.
pub const OXIDE_ENGINE_ABI_LABEL: &[u8] = b"quickjs-oxide-core-oxbc-v4";

/// Append-only `.pkb` section kind identifiers (`contracts/spec/bundle.ts` `BUNDLE_SECTION`).
pub mod section {
    pub const IDENTITY: u32 = 1;
    pub const PLAN: u32 = 2;
    pub const JS: u32 = 3;
    pub const PAK: u32 = 4;
    pub const ICON: u32 = 5;
    pub const BYTECODE: u32 = 6;
    pub const HOST_INPUTS: u32 = 7;
    pub const WORKER_JS: u32 = 8;
    pub const WORKER_BYTECODE: u32 = 9;
}

/// Human-readable diagnostic name for known `.pkb` section kinds.
pub const fn section_name(kind: u32) -> &'static str {
    match kind {
        section::IDENTITY => "identity",
        section::PLAN => "plan",
        section::JS => "js",
        section::PAK => "pak",
        section::ICON => "icon",
        section::BYTECODE => "bytecode",
        section::HOST_INPUTS => "hostInputs",
        section::WORKER_JS => "workerJs",
        section::WORKER_BYTECODE => "workerBytecode",
        _ => "unknown",
    }
}

/// One section inside a `.pkb` bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkbSection {
    pub kind: u32,
    pub bytes: Vec<u8>,
}

/// Parsed or constructible `.pkb` (`PKBD` v1) bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkbBundle {
    pub host_abi: u32,
    pub profile_hash: [u8; 32],
    pub sections: Vec<PkbSection>,
}

impl PkbBundle {
    /// Look up a section payload by `kind`.
    pub fn section(&self, kind: u32) -> Option<&[u8]> {
        self.sections
            .iter()
            .find(|s| s.kind == kind)
            .map(|s| s.bytes.as_slice())
    }
}

/// Decoded `identity` section (`section::IDENTITY` = `1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkbIdentity {
    pub output: String,
    pub id: String,
    pub title: String,
}

/// Decoded `QJBC` v1 48-byte bytecode envelope (`section::BYTECODE` = `6` / `9`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QjbcEnvelope {
    pub engine_abi: [u8; ENGINE_ABI_BYTES],
    pub bytecode: Vec<u8>,
}

/// Errors produced when encoding, decoding, or repacking `.pkb` bundles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PkbError {
    Truncated,
    BadMagic(u32),
    UnsupportedVersion(u32),
    FooterHashMismatch { expected: u64, actual: u64 },
    PayloadHashMismatch { expected: u64, actual: u64 },
    BadLayout(&'static str),
    DuplicateSectionKind(u32),
    Overflow,
    BadUtf8,
    IdentityStringTooLong,
    EmptyBytecodePayload,
    BadQjbcMagic(u32),
    UnsupportedQjbcVersion(u32),
    BadQjbcHeaderSize(u32),
    UnsupportedQjbcFlags(u32),
    InvalidOxbcMagic,
    MissingPakSection,
    Pak(PakError),
}

impl fmt::Display for PkbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("pkb: truncated bundle"),
            Self::BadMagic(m) => {
                write!(
                    f,
                    "pkb: bad magic 0x{m:08x} (expected 0x{BUNDLE_MAGIC:08x})"
                )
            }
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "pkb: unsupported version {v} (expected {BUNDLE_VERSION})"
                )
            }
            Self::FooterHashMismatch { expected, actual } => write!(
                f,
                "pkb: footer FNV-1a64 mismatch (expected 0x{expected:016x}, computed 0x{actual:016x})"
            ),
            Self::PayloadHashMismatch { expected, actual } => write!(
                f,
                "pkb: payload FNV-1a64 mismatch (expected 0x{expected:016x}, computed 0x{actual:016x})"
            ),
            Self::BadLayout(detail) => write!(f, "pkb: invalid layout ({detail})"),
            Self::DuplicateSectionKind(k) => write!(f, "pkb: duplicate section kind {k}"),
            Self::Overflow => f.write_str("pkb: bundle size exceeds u32"),
            Self::BadUtf8 => f.write_str("pkb: invalid UTF-8 in identity section"),
            Self::IdentityStringTooLong => f.write_str("pkb: identity string exceeds u16 length"),
            Self::EmptyBytecodePayload => f.write_str("pkb: bytecode envelope payload is empty"),
            Self::BadQjbcMagic(m) => write!(
                f,
                "pkb: bad QJBC envelope magic 0x{m:08x} (expected 0x{QJBC_MAGIC:08x})"
            ),
            Self::UnsupportedQjbcVersion(v) => {
                write!(f, "pkb: unsupported QJBC envelope version {v}")
            }
            Self::BadQjbcHeaderSize(s) => write!(f, "pkb: invalid QJBC header size {s}"),
            Self::UnsupportedQjbcFlags(fl) => {
                write!(f, "pkb: unsupported QJBC envelope flags 0x{fl:08x}")
            }
            Self::InvalidOxbcMagic => f.write_str("pkb: bytecode image does not start with OXBC"),
            Self::MissingPakSection => {
                f.write_str("pkb: bundle has no SECTION_PAK (kind=4) to patch with styles")
            }
            Self::Pak(e) => write!(f, "pkb: {e}"),
        }
    }
}

impl std::error::Error for PkbError {}

impl From<PakError> for PkbError {
    fn from(e: PakError) -> Self {
        Self::Pak(e)
    }
}

/// FNV-1a 64-bit hash over byte chunks, matching PocketJS `fnv1a64` and `pack_oxide_pkb.py`.
pub fn fnv1a64(chunks: &[&[u8]]) -> u64 {
    let mut h = FNV64_OFFSET_BASIS;
    for chunk in chunks {
        for &b in *chunk {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV64_PRIME);
        }
    }
    h
}

/// Pure safe-Rust FIPS 180-4 SHA-256 implementation for 32-byte engine ABI & profile digests.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let rem = (data.len() + 1) % 64;
    let pad_zeros = if rem <= 56 { 56 - rem } else { 120 - rem };
    let mut padded = Vec::with_capacity(data.len() + 1 + pad_zeros + 8);
    padded.extend_from_slice(data);
    padded.push(0x80);
    padded.resize(padded.len() + pad_zeros, 0);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, word_bytes) in w.iter_mut().take(16).zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word_bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Default 32-byte `QJBC` engine ABI digest (`SHA-256("quickjs-oxide-core-oxbc-v4")`),
/// identical byte-for-byte to `pack_oxide_pkb.py`.
pub fn default_oxide_engine_abi() -> [u8; ENGINE_ABI_BYTES] {
    sha256(OXIDE_ENGINE_ABI_LABEL)
}

/// Narrowed 32-byte semantic `.oxc` bytecode format fingerprint (`E10`,
/// `oxide_core::bytecode::image::image_engine_fingerprint()`).
pub fn semantic_format_engine_abi() -> [u8; ENGINE_ABI_BYTES] {
    oxide_core::bytecode::image::image_engine_fingerprint()
}

/// Build-specific 32-byte `QJBC` engine ABI digest derived from `oxide_core`'s `ENGINE_FINGERPRINT`.
pub fn build_fingerprint_engine_abi() -> [u8; ENGINE_ABI_BYTES] {
    let desc = format!(
        "quickjs-oxide-core-oxbc-v4:{}",
        oxide_core::bytecode::image::ENGINE_FINGERPRINT
    );
    sha256(desc.as_bytes())
}

/// Encode a 48-byte `QJBC` v1 bytecode envelope around `bytecode`.
pub fn encode_qjbc_envelope(
    engine_abi: &[u8; ENGINE_ABI_BYTES],
    bytecode: &[u8],
) -> Result<Vec<u8>, PkbError> {
    if bytecode.is_empty() {
        return Err(PkbError::EmptyBytecodePayload);
    }
    let mut out = Vec::with_capacity(QJBC_HEADER_SIZE + bytecode.len());
    out.extend_from_slice(&QJBC_MAGIC.to_le_bytes());
    out.extend_from_slice(&QJBC_VERSION.to_le_bytes());
    out.extend_from_slice(&(QJBC_HEADER_SIZE as u32).to_le_bytes());
    out.extend_from_slice(&QJBC_FLAGS.to_le_bytes());
    out.extend_from_slice(engine_abi);
    out.extend_from_slice(bytecode);
    debug_assert_eq!(out.len(), QJBC_HEADER_SIZE + bytecode.len());
    Ok(out)
}

/// Decode a `QJBC` v1 48-byte bytecode envelope.
pub fn decode_qjbc_envelope(bytes: &[u8]) -> Result<QjbcEnvelope, PkbError> {
    if bytes.len() < QJBC_HEADER_SIZE {
        return Err(PkbError::Truncated);
    }
    let magic = rd_u32(bytes, 0)?;
    if magic != QJBC_MAGIC {
        return Err(PkbError::BadQjbcMagic(magic));
    }
    let version = rd_u32(bytes, 4)?;
    if version != QJBC_VERSION {
        return Err(PkbError::UnsupportedQjbcVersion(version));
    }
    let header_size = rd_u32(bytes, 8)?;
    if header_size as usize != QJBC_HEADER_SIZE {
        return Err(PkbError::BadQjbcHeaderSize(header_size));
    }
    let flags = rd_u32(bytes, 12)?;
    if flags != QJBC_FLAGS {
        return Err(PkbError::UnsupportedQjbcFlags(flags));
    }
    if bytes.len() == QJBC_HEADER_SIZE {
        return Err(PkbError::EmptyBytecodePayload);
    }
    let mut engine_abi = [0u8; ENGINE_ABI_BYTES];
    engine_abi.copy_from_slice(&bytes[16..48]);
    Ok(QjbcEnvelope {
        engine_abi,
        bytecode: bytes[QJBC_HEADER_SIZE..].to_vec(),
    })
}

/// Encode `section::IDENTITY` (`u16` LE length-prefixed `output`, `id`, `title`).
pub fn encode_identity(identity: &PkbIdentity) -> Result<Vec<u8>, PkbError> {
    let mut out = Vec::new();
    for s in [&identity.output, &identity.id, &identity.title] {
        let len = u16::try_from(s.len()).map_err(|_| PkbError::IdentityStringTooLong)?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }
    Ok(out)
}

/// Decode `section::IDENTITY` (`u16` LE length-prefixed `output`, `id`, `title`).
pub fn decode_identity(bytes: &[u8]) -> Result<PkbIdentity, PkbError> {
    let mut off = 0usize;
    let mut fields = [String::new(), String::new(), String::new()];
    for slot in &mut fields {
        let len_slice = bytes.get(off..off + 2).ok_or(PkbError::Truncated)?;
        let len = usize::from(u16::from_le_bytes([len_slice[0], len_slice[1]]));
        off += 2;
        let raw = bytes.get(off..off + len).ok_or(PkbError::Truncated)?;
        *slot = std::str::from_utf8(raw)
            .map_err(|_| PkbError::BadUtf8)?
            .to_owned();
        off += len;
    }
    Ok(PkbIdentity {
        output: std::mem::take(&mut fields[0]),
        id: std::mem::take(&mut fields[1]),
        title: std::mem::take(&mut fields[2]),
    })
}

#[inline]
fn align_up(n: usize) -> Result<usize, PkbError> {
    n.checked_add(BUNDLE_ALIGN - 1)
        .map(|v| v & !(BUNDLE_ALIGN - 1))
        .ok_or(PkbError::Overflow)
}

#[inline]
fn rd_u32(bytes: &[u8], off: usize) -> Result<u32, PkbError> {
    let s = bytes.get(off..off + 4).ok_or(PkbError::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
fn rd_u64(bytes: &[u8], off: usize) -> Result<u64, PkbError> {
    let s = bytes.get(off..off + 8).ok_or(PkbError::Truncated)?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// Pack a [`PkbBundle`] into `.pkb` (`PKBD` v1) bytes with sorted sections, 16-byte payload
/// alignment, header payload FNV-1a64 hash, and 8-byte footer FNV-1a64 checksum.
pub fn pack_pkb(bundle: &PkbBundle) -> Result<Vec<u8>, PkbError> {
    let mut sections: Vec<&PkbSection> = bundle.sections.iter().collect();
    sections.sort_by_key(|s| s.kind);
    for pair in sections.windows(2) {
        if pair[0].kind == pair[1].kind {
            return Err(PkbError::DuplicateSectionKind(pair[0].kind));
        }
    }

    let table_bytes = sections
        .len()
        .checked_mul(BUNDLE_SECTION_SIZE)
        .ok_or(PkbError::Overflow)?;
    let table_end = BUNDLE_HEADER_SIZE
        .checked_add(table_bytes)
        .ok_or(PkbError::Overflow)?;
    let mut cursor = align_up(table_end)?;
    let mut payload_offsets = Vec::with_capacity(sections.len());
    for s in &sections {
        payload_offsets.push(cursor);
        let end = cursor
            .checked_add(s.bytes.len())
            .ok_or(PkbError::Overflow)?;
        cursor = align_up(end)?;
    }

    let total = cursor
        .checked_add(BUNDLE_FOOTER_SIZE)
        .ok_or(PkbError::Overflow)?;
    let _ = u32::try_from(total).map_err(|_| PkbError::Overflow)?;
    let section_count_u32 = u32::try_from(sections.len()).map_err(|_| PkbError::Overflow)?;

    let payload_slices: Vec<&[u8]> = sections.iter().map(|s| s.bytes.as_slice()).collect();
    let payload_hash = fnv1a64(&payload_slices);

    let mut out = vec![0u8; total];
    out[0..4].copy_from_slice(&BUNDLE_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&BUNDLE_VERSION.to_le_bytes());
    out[8..12].copy_from_slice(&bundle.host_abi.to_le_bytes());
    out[12..16].copy_from_slice(&section_count_u32.to_le_bytes());
    out[16..24].copy_from_slice(&payload_hash.to_le_bytes());
    out[24..56].copy_from_slice(&bundle.profile_hash);
    // 56..64 reserved (already 0)

    for (idx, s) in sections.iter().enumerate() {
        let entry = BUNDLE_HEADER_SIZE + idx * BUNDLE_SECTION_SIZE;
        let off = payload_offsets[idx];
        out[entry..entry + 4].copy_from_slice(&s.kind.to_le_bytes());
        // entry + 4..8 reserved/flags = 0
        out[entry + 8..entry + 12].copy_from_slice(&(off as u32).to_le_bytes());
        out[entry + 12..entry + 16].copy_from_slice(&(s.bytes.len() as u32).to_le_bytes());
        out[off..off + s.bytes.len()].copy_from_slice(&s.bytes);
    }

    let footer_off = total - BUNDLE_FOOTER_SIZE;
    let bundle_hash = fnv1a64(&[&out[..footer_off]]);
    out[footer_off..total].copy_from_slice(&bundle_hash.to_le_bytes());
    Ok(out)
}

/// Unpack and verify a `.pkb` (`PKBD` v1) bundle, checking magic, version, layout invariants,
/// payload FNV-1a64 hash, and footer FNV-1a64 checksum.
pub fn unpack_pkb(bytes: &[u8]) -> Result<PkbBundle, PkbError> {
    unpack_pkb_with_options(bytes, false)
}

/// Unpack a `.pkb` (`PKBD` v1) bundle, optionally skipping the FNV-1a64 hash checks.
pub fn unpack_pkb_with_options(bytes: &[u8], skip_hash_check: bool) -> Result<PkbBundle, PkbError> {
    if bytes.len() < 8 {
        return Err(PkbError::Truncated);
    }
    let magic = rd_u32(bytes, 0)?;
    if magic != BUNDLE_MAGIC {
        return Err(PkbError::BadMagic(magic));
    }
    let version = rd_u32(bytes, 4)?;
    if version != BUNDLE_VERSION {
        return Err(PkbError::UnsupportedVersion(version));
    }
    if bytes.len() < BUNDLE_HEADER_SIZE + BUNDLE_FOOTER_SIZE {
        return Err(PkbError::Truncated);
    }

    let payload_end = bytes.len() - BUNDLE_FOOTER_SIZE;
    let footer_hash = rd_u64(bytes, payload_end)?;
    if !skip_hash_check {
        let actual_footer = fnv1a64(&[&bytes[..payload_end]]);
        if footer_hash != actual_footer {
            return Err(PkbError::FooterHashMismatch {
                expected: footer_hash,
                actual: actual_footer,
            });
        }
    }

    if rd_u32(bytes, 56)? != 0 || rd_u32(bytes, 60)? != 0 {
        return Err(PkbError::BadLayout("reserved header words must be zero"));
    }

    let host_abi = rd_u32(bytes, 8)?;
    let section_count = rd_u32(bytes, 12)? as usize;
    let expected_payload_hash = rd_u64(bytes, 16)?;
    let mut profile_hash = [0u8; 32];
    profile_hash.copy_from_slice(&bytes[24..56]);

    let table_bytes = section_count
        .checked_mul(BUNDLE_SECTION_SIZE)
        .ok_or(PkbError::Truncated)?;
    let table_end = BUNDLE_HEADER_SIZE
        .checked_add(table_bytes)
        .ok_or(PkbError::Truncated)?;
    if table_end > payload_end {
        return Err(PkbError::BadLayout("section table exceeds bundle"));
    }

    let mut payload_cursor = align_up(table_end)?;
    let mut sections = Vec::with_capacity(section_count);
    let mut prev_kind: Option<u32> = None;

    for idx in 0..section_count {
        let entry = BUNDLE_HEADER_SIZE + idx * BUNDLE_SECTION_SIZE;
        let kind = rd_u32(bytes, entry)?;
        let reserved = rd_u32(bytes, entry + 4)?;
        let offset = rd_u32(bytes, entry + 8)? as usize;
        let size = rd_u32(bytes, entry + 12)? as usize;

        if prev_kind.is_some_and(|pk| pk >= kind) {
            return Err(PkbError::BadLayout("section kinds must strictly increase"));
        }
        if reserved != 0 {
            return Err(PkbError::BadLayout("reserved section word must be zero"));
        }
        if offset != payload_cursor {
            return Err(PkbError::BadLayout(
                "non-contiguous or unaligned section payload",
            ));
        }
        let sec_end = offset
            .checked_add(size)
            .filter(|&end| end <= payload_end)
            .ok_or(PkbError::BadLayout("section payload exceeds bundle"))?;

        prev_kind = Some(kind);
        sections.push(PkbSection {
            kind,
            bytes: bytes[offset..sec_end].to_vec(),
        });
        payload_cursor = align_up(sec_end)?;
    }

    if payload_cursor != payload_end {
        return Err(PkbError::BadLayout("trailing bytes before footer"));
    }

    if !skip_hash_check {
        let payload_slices: Vec<&[u8]> = sections.iter().map(|s| s.bytes.as_slice()).collect();
        let actual_payload_hash = fnv1a64(&payload_slices);
        if expected_payload_hash != actual_payload_hash {
            return Err(PkbError::PayloadHashMismatch {
                expected: expected_payload_hash,
                actual: actual_payload_hash,
            });
        }
    }

    Ok(PkbBundle {
        host_abi,
        profile_hash,
        sections,
    })
}

/// Repack an existing `.pkb` bundle with precompiled `OXBC` bytecode (wrapped in a `QJBC` v1
/// envelope as section 6) and an optional `DCST` `styles.bin` patched into `ui:styles` of its
/// `.pak` section (kind 4), recomputing all alignment and FNV-1a64 checksums.
///
/// When `engine_abi` is `None` and `keep_js_section` is `false`, this matches
/// `tools/pack_oxide_pkb.py` + `tools/compile_oxide_styles.ts` byte-for-byte.
pub fn repack_pkb_for_oxide(
    input_pkb: &[u8],
    oxbc_bytes: &[u8],
    styles_bin: Option<&[u8]>,
    engine_abi: Option<[u8; ENGINE_ABI_BYTES]>,
    keep_js_section: bool,
) -> Result<Vec<u8>, PkbError> {
    if !oxide_core::bytecode::image::has_magic(oxbc_bytes) {
        return Err(PkbError::InvalidOxbcMagic);
    }

    let mut bundle = unpack_pkb(input_pkb)?;
    bundle.sections.retain(|s| {
        if s.kind == section::BYTECODE {
            false
        } else if s.kind == section::JS {
            keep_js_section
        } else {
            true
        }
    });

    if let Some(dcst) = styles_bin {
        let pak_sec = bundle
            .sections
            .iter_mut()
            .find(|s| s.kind == section::PAK)
            .ok_or(PkbError::MissingPakSection)?;
        pak_sec.bytes = patch_pak_with_dcst(&pak_sec.bytes, dcst)?;
    }

    let abi = engine_abi.unwrap_or_else(default_oxide_engine_abi);
    let envelope = encode_qjbc_envelope(&abi, oxbc_bytes)?;
    bundle.sections.push(PkbSection {
        kind: section::BYTECODE,
        bytes: envelope,
    });

    pack_pkb(&bundle)
}
