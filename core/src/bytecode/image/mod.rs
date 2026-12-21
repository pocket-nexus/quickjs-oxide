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
pub use encode::{StaticImageData, encode_script, encode_static_script};

#[cfg(any(feature = "image-encode", feature = "static-code"))]
const STATIC_MAGIC: &[u8; 4] = b"OXRS";

/// An image emitted as a Rust expression by `qjsc --rust`. The metadata
/// holds the per-unit counts. The typed instructions stay in read-only
/// memory for the runtime's lifetime, including after relocation.
#[cfg(feature = "static-code")]
#[derive(Clone, Copy, Debug)]
pub struct StaticImage {
    pub metadata: &'static [u8],
    pub instructions: &'static [super::Insn],
}

const MAGIC: &[u8; 4] = b"OXBC";
/// OXBC revision. Earlier experimental formats are deliberately incompatible.
pub const VERSION: u16 = 6;
const HEADER_SIZE: u16 = 28;
const NONE: u32 = u32::MAX;

/// Target-independent compatibility stamp. Only the resulting number is
/// linked into the loader. Schema changes also bump [`VERSION`].
pub const ENGINE_FINGERPRINT: u64 = {
    const fn mix(mut hash: u64, text: &[u8]) -> u64 {
        let mut i = 0;
        while i < text.len() {
            hash = (hash ^ text[i] as u64).wrapping_mul(0x100_0000_01b3);
            i += 1;
        }
        hash.wrapping_mul(0x100_0000_01b3)
    }

    let mut hash = mix(0xcbf2_9ce4_8422_2325, env!("CARGO_PKG_VERSION").as_bytes());
    let mut i = 0;
    while i < super::Opcode::ALL.len() {
        let op = super::Opcode::ALL[i];
        hash = mix(hash, op.name().as_bytes());
        hash = mix(hash, &[op as u8, op.format() as u8]);
        i += 1;
    }
    i = 0;
    while i < crate::builtins::Native::ALL.len() {
        let native = crate::builtins::Native::ALL[i];
        hash = mix(hash, native.js_name().as_bytes());
        hash = mix(hash, &native.length().to_le_bytes());
        hash = mix(hash, &[native.is_constructor() as u8]);
        i += 1;
    }
    hash
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    Allocation,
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
            Self::Allocation => f.write_str("out of memory decoding code image"),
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

impl From<ImageError> for LoadError {
    fn from(error: ImageError) -> Self {
        match error {
            ImageError::Allocation => Self::Heap(HeapError::OutOfMemory),
            other => Self::Rejected(other),
        }
    }
}

struct ImageUnit {
    code: CodeUnit,
    constants: Vec<Constant>,
}

enum Text<'a> {
    Latin1(&'a [u8]),
    #[cfg(feature = "static-code")]
    StaticLatin1(&'static [u8]),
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

#[cfg(all(test, feature = "image-encode"))]
mod tests;
