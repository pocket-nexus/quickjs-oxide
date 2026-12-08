//! Portable code images of precompiled classic scripts, with a separate
//! verification step before any program code or host callback can run.
//!
//! Images contain compiler output and literal data. Use the same publisher
//! trust policy as for native code: the checksum detects damage and the
//! validator checks publication invariants, neither authenticates a publisher.

mod decode;
#[cfg(feature = "image-encode")]
mod encode;
mod wire;

use alloc::{boxed::Box, vec::Vec};
use core::fmt;

use super::{CodeUnit, ValidateError};
use crate::{HeapError, StringId, Value};
use wire::Reader;
#[cfg(feature = "image-encode")]
use wire::Writer;

pub use decode::ScriptImage;
#[cfg(feature = "image-encode")]
pub use encode::encode_script;

const MAGIC: &[u8; 4] = b"OXBC";
const VERSION: u16 = 5;
const HEADER_SIZE: u16 = 48;
const NONE: u32 = u32::MAX;

/// Whether `bytes` begins with the Oxide code image header magic (`OXBC`).
#[inline]
pub fn has_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// Full-core build fingerprint used by `.oxs` position-independent heap snapshots.
pub const ENGINE_FINGERPRINT: &str = env!("OXIDE_IMAGE_FINGERPRINT");

/// Narrowed 256-bit hex fingerprint of the semantic `.oxc` bytecode format (`E10`).
pub const IMAGE_FORMAT_FINGERPRINT_HEX: &str = env!("OXIDE_BC_FORMAT_FINGERPRINT");

const fn hex_nibble(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => panic!("invalid hex nibble in OXIDE_BC_FORMAT_FINGERPRINT"),
    }
}

const IMAGE_ENGINE_FINGERPRINT_BYTES: [u8; 32] = {
    let hex = IMAGE_FORMAT_FINGERPRINT_HEX.as_bytes();
    assert!(hex.len() == 64, "expected 64-char SHA-256 hex fingerprint");
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (hex_nibble(hex[i * 2]) << 4) | hex_nibble(hex[i * 2 + 1]);
        i += 1;
    }
    out
};

/// Returns the 32-byte semantic bytecode format fingerprint expected by this
/// engine build when loading `.oxc` images (`E10`).
#[inline]
pub const fn image_engine_fingerprint() -> [u8; 32] {
    IMAGE_ENGINE_FINGERPRINT_BYTES
}

/// Reads the 32-byte engine compatibility fingerprint from an `.oxc` image
/// header without decoding or validating its body (`E10`).
pub fn peek_image_fingerprint(bytes: &[u8]) -> Result<[u8; 32], ImageError> {
    let mut reader = Reader(bytes);
    if reader.take(4)? != MAGIC {
        return Err(ImageError::Format);
    }
    let version = reader.u16()?;
    if version != VERSION {
        return Err(ImageError::Version(version));
    }
    if reader.u16()? != HEADER_SIZE {
        return Err(ImageError::Format);
    }
    let _body_len = reader.u32()?;
    let raw = reader.take(32)?;
    let mut fp = [0u8; 32];
    fp.copy_from_slice(raw);
    Ok(fp)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    Format,
    Version(u16),
    Fingerprint,
    Checksum,
    Malformed,
    InvalidCode(ValidateError),
    UnsupportedScript,
    TooLarge,
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format => f.write_str("invalid Oxide code image header"),
            Self::Version(version) => write!(f, "unsupported Oxide code image version {version}"),
            Self::Fingerprint => f.write_str("Oxide code image engine fingerprint does not match"),
            Self::Checksum => f.write_str("Oxide code image checksum does not match"),
            Self::Malformed => f.write_str("malformed Oxide code image"),
            Self::InvalidCode(error) => error.fmt(f),
            Self::UnsupportedScript => f.write_str("cannot encode this Oxide script"),
            Self::TooLarge => f.write_str("Oxide code image is too large"),
        }
    }
}

impl core::error::Error for ImageError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// Rejected before instantiation. A host with a compiler may try source.
    Rejected(ImageError),
    /// The accepted image could not be instantiated in this runtime.
    Heap(HeapError),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(error) => error.fmt(f),
            Self::Heap(error) => error.fmt(f),
        }
    }
}

impl core::error::Error for LoadError {}

struct ImageUnit {
    code: CodeUnit,
    constants: Vec<Constant>,
}

enum Text<'a> {
    Latin1(&'a [u8]),
    Utf16(&'a [u8]),
}

enum Constant {
    Scalar(Value),
    String(u32),
    BigInt {
        negative: bool,
        limbs: Box<[u64]>,
    },
    /// String table indexes, with NONE for invalid escapes in cooked text.
    Template(Box<[(u32, u32)]>),
}

fn text_ref(index: u32, count: usize) -> Result<u32, ImageError> {
    if (index as usize) < count {
        Ok(index)
    } else {
        Err(ImageError::Malformed)
    }
}

fn wire_atom(index: u32) -> StringId {
    StringId(index)
}
