//! Perceus-UI Linear Application Protocol (version 1) host contract, headless
//! backends, runtime driver, and deterministic tape recorder/replayer.
//!
//! Everything in this module depends only on `no_std` + `alloc` and
//! [`Runtime`], so embedded targets, benchmarks, and `qjsc ui test` / `replay`
//! share the exact same protocol state machine.

use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    rc::Rc,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::{cell::RefCell, fmt};

use crate::embed::NativeCx;
use crate::heap::HeapError;
use crate::heap::buffer::ElementKind;
use crate::heap::gc::Handle;
use crate::runtime::{Intrinsic, Runtime};
use crate::value::{ObjectId, Value};
use crate::vm::native::{HostFn, NativeCall};
use crate::vm::{ErrorKind, Throw};

// ---------------------------------------------------------------------------
// Protocol v1 constants
// ---------------------------------------------------------------------------

/// Protocol version supported by [`LinearAppDriver`].
pub const PROTOCOL_VERSION: u32 = 1;

/// Root scene node handle created automatically by every host at startup.
pub const ROOT_NODE_ID: u32 = 1;

/// Node type `0`: container view (`View`).
pub const NODE_VIEW: u8 = 0;
/// Node type `1`: text leaf (`Text`).
pub const NODE_TEXT: u8 = 1;
/// Node type `2`: image / sprite leaf (`Image`).
pub const NODE_IMAGE: u8 = 2;
/// Node type `3`: compositor surface (`Surface`).
pub const NODE_SURFACE: u8 = 3;

/// Default logical viewport width (PocketJS 466x466 round/square display).
pub const DEFAULT_VIEWPORT_W: i32 = 466;
/// Default logical viewport height.
pub const DEFAULT_VIEWPORT_H: i32 = 466;
/// Default virtual clock tick rate in Hz.
pub const DEFAULT_TICK_HZ: u32 = 60;

/// Bit 0 returned by `app.pre`: run owning `app.step(root)`.
pub const PRE_FLAG_STEP: u32 = 1 << 0;
/// Bit 1 returned by `app.pre`: run borrowing `app.view(root)`.
pub const PRE_FLAG_VIEW: u32 = 1 << 1;
/// Bit 2 returned by `app.pre`: run borrowing `app.checkpoint(root)` after view.
pub const PRE_FLAG_CHECKPOINT: u32 = 1 << 2;

/// Bit 30 in a packed touch contact word marks a cancelled contact.
pub const TOUCH_CANCEL_BIT: u32 = 1 << 30;

// Batched numeric command-buffer opcodes (`Int32Array` words).
/// `[CMD_NOP]` (1 word).
pub const CMD_NOP: i32 = 0;
/// `[CMD_CREATE_NODE, node_type]` (2 words).
pub const CMD_CREATE_NODE: i32 = 1;
/// `[CMD_CREATE_NODE_WITH_ID, id, node_type]` (3 words).
pub const CMD_CREATE_NODE_WITH_ID: i32 = 2;
/// `[CMD_DESTROY_NODE, id]` (2 words).
pub const CMD_DESTROY_NODE: i32 = 3;
/// `[CMD_INSERT_BEFORE, parent, child, anchor]` (4 words).
pub const CMD_INSERT_BEFORE: i32 = 4;
/// `[CMD_REMOVE_CHILD, parent, child]` (3 words).
pub const CMD_REMOVE_CHILD: i32 = 5;
/// `[CMD_SET_STYLE, id, style_id]` (3 words).
pub const CMD_SET_STYLE: i32 = 6;
/// `[CMD_SET_PROP_BITS, id, prop_id, lo_u32_bits, hi_u32_bits]` (5 words).
pub const CMD_SET_PROP_BITS: i32 = 7;
/// `[CMD_SET_PROP_INT, id, prop_id, int32_value]` (4 words).
pub const CMD_SET_PROP_INT: i32 = 8;
/// `[CMD_SET_IMAGE, id, texture]` (3 words).
pub const CMD_SET_IMAGE: i32 = 9;
/// `[CMD_SET_FOCUS, id]` (2 words).
pub const CMD_SET_FOCUS: i32 = 10;
/// `[CMD_SET_ACTIVE, id, on]` (3 words).
pub const CMD_SET_ACTIVE: i32 = 11;
/// `[CMD_SET_NODE_BOUNDS, id, x, y, w, h]` (6 words).
pub const CMD_SET_NODE_BOUNDS: i32 = 12;
/// `[CMD_SET_TEXT_UTF8, id, byte_len, ...packed_le_words]` (`3 + ceil(byte_len / 4)` words).
pub const CMD_SET_TEXT_UTF8: i32 = 13;

/// Canonical PocketJS `PROP` ID table (`contracts/spec/spec.ts` / `engine/spec/src/lib.rs::prop`, 1:1).
///
/// Single source of truth shared by the Perceus-UI compiler (`view::host_style_prop_id`),
/// front-end validator (`PUI504`), and protocol contract tests against `packages/perceus-ui`
/// and PocketJS's `spec::prop` enum.
pub const HOST_STYLE_PROPS: &[(&str, i32)] = &[
    // Layout (1..63)
    ("width", 1),
    ("height", 2),
    ("minW", 3),
    ("minH", 4),
    ("maxW", 5),
    ("maxH", 6),
    ("paddingT", 8),
    ("paddingR", 9),
    ("paddingB", 10),
    ("paddingL", 11),
    ("marginT", 12),
    ("marginR", 13),
    ("marginB", 14),
    ("marginL", 15),
    ("gap", 16),
    ("flexDir", 17),
    ("justify", 18),
    ("align", 19),
    ("grow", 20),
    ("shrink", 21),
    ("basis", 22),
    ("flexWrap", 23),
    ("posType", 24),
    ("insetT", 25),
    ("insetR", 26),
    ("insetB", 27),
    ("insetL", 28),
    ("display", 29),
    ("overflow", 30),
    ("zIndex", 31),
    ("hitPass", 32),
    ("contain", 33),
    // Visual (64..95)
    ("bgColor", 64),
    ("gradFrom", 65),
    ("gradTo", 66),
    ("gradDir", 67),
    ("radius", 68),
    ("opacity", 69),
    ("borderColor", 70),
    ("borderWidth", 71),
    ("shadow", 72),
    ("bevelOuterLight", 77),
    ("bevelOuterDark", 78),
    ("bevelInnerLight", 79),
    ("bevelInnerDark", 80),
    ("bevelWidth", 81),
    ("gradVia", 82),
    ("gradViaPos", 83),
    ("cursor", 84),
    // Text (96..127)
    ("textColor", 96),
    ("fontSlot", 97),
    ("textAlign", 98),
    ("lineHeight", 99),
    ("tracking", 100),
    ("textWrap", 101),
    // Transform & Arc (128..159)
    ("translateX", 128),
    ("translateY", 129),
    ("scale", 130),
    ("rotate", 131),
    ("scaleX", 132),
    ("scaleY", 133),
    ("originX", 134),
    ("originY", 135),
    ("rotateX", 136),
    ("rotateY", 137),
    ("translateZ", 138),
    ("perspective", 139),
    ("arcStart", 140),
    ("arcSweep", 141),
    ("arcWidth", 142),
    ("skewX", 143),
];

/// Look up the PocketJS `PROP` ID for a dynamic `style={{ ... }}` key.
#[must_use]
pub fn host_style_prop_id(name: &str) -> Option<i32> {
    HOST_STYLE_PROPS
        .iter()
        .find_map(|&(k, id)| (k == name).then_some(id))
}

/// Suggest the closest valid PocketJS `style` property name (if within edit distance 3 or common CSS alias).
#[must_use]
pub fn nearest_host_style_prop(name: &str) -> Option<&'static str> {
    match name {
        "backgroundColor" | "background" => return Some("bgColor"),
        "color" => return Some("textColor"),
        "borderRadius" => return Some("radius"),
        "top" => return Some("insetT"),
        "right" => return Some("insetR"),
        "bottom" => return Some("insetB"),
        "left" => return Some("insetL"),
        "flexDirection" => return Some("flexDir"),
        "justifyContent" => return Some("justify"),
        "alignItems" => return Some("align"),
        "flexGrow" => return Some("grow"),
        "flexShrink" => return Some("shrink"),
        "flexBasis" => return Some("basis"),
        "position" => return Some("posType"),
        "transformOriginX" => return Some("originX"),
        "transformOriginY" => return Some("originY"),
        _ => {}
    }
    let a: Vec<char> = name.chars().collect();
    let mut best: Option<(&'static str, usize)> = None;
    for &(cand, _) in HOST_STYLE_PROPS {
        let b: Vec<char> = cand.chars().collect();
        let m = a.len();
        let n = b.len();
        if m.abs_diff(n) > 3 {
            continue;
        }
        let mut prev: Vec<usize> = (0..=n).collect();
        let mut curr = vec![0usize; n + 1];
        for i in 1..=m {
            curr[0] = i;
            for j in 1..=n {
                let cost = usize::from(!a[i - 1].eq_ignore_ascii_case(&b[j - 1]));
                curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            }
            core::mem::swap(&mut prev, &mut curr);
        }
        let dist = prev[n];
        if dist <= 3 && best.is_none_or(|(_, bd)| dist < bd) {
            best = Some((cand, dist));
        }
    }
    best.map(|(s, _)| s)
}

// Handle packing: 11-bit generation (bits 20..30) | 20-bit slot index (bits 0..19).
// Fits strictly in positive `i32` (`1..=0x7FFF_FFFF`), with generation 0 giving
// plain sequential IDs `1, 2, 3, ...` on initial allocation.
const SLOT_BITS: u32 = 20;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;
const GEN_MASK: u16 = 0x07FF;
const DEFAULT_ROW_HEIGHT: i32 = 24;

// FNV-1a 64-bit constants for deterministic scene checksums.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const CANONICAL_F64_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

#[inline]
fn fnv1a_byte(hash: &mut u64, byte: u8) {
    *hash ^= u64::from(byte);
    *hash = hash.wrapping_mul(FNV_PRIME);
}

#[inline]
fn fnv1a_bytes(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        fnv1a_byte(hash, b);
    }
}

/// Canonicalizes `f64` bit patterns so `-0.0` and `+0.0` hash identically and
/// every NaN payload hashes as canonical quiet NaN.
#[inline]
pub fn canonical_f64_bits(value: f64) -> u64 {
    if value == 0.0 {
        0
    } else if value.is_nan() {
        CANONICAL_F64_NAN_BITS
    } else {
        value.to_bits()
    }
}

/// Deterministic text width measurement shared by headless hosts.
///
/// Uses exact dyadic floating-point advances (`0.5 * px` for narrow glyphs and
/// `1.0 * px` for wide CJK/emoji code points) so measurements have zero
/// cross-platform rounding drift.
pub fn deterministic_measure_text(text: &str, font_slot: u16) -> f64 {
    let font_px = match font_slot {
        0 => 14.0,
        1 => 16.0,
        2 => 20.0,
        3 => 24.0,
        4 => 32.0,
        other => 14.0 + f64::from(other.min(32)) * 2.0,
    };
    let mut half_em_units: u64 = 0;
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        if (ch as u32) >= 0x1100 {
            half_em_units += 2;
        } else {
            half_em_units += 1;
        }
    }
    (half_em_units as f64) * (font_px * 0.5)
}

/// Canonicalizes a Tailwind-like class string by splitting on ASCII whitespace,
/// sorting tokens lexicographically, and deduplicating identical tokens.
fn canonicalize_style_classes(class_str: &str) -> Option<String> {
    let mut tokens: Vec<&str> = class_str.split_ascii_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    tokens.sort_unstable();
    tokens.dedup();
    let mut out = String::new();
    for (idx, tok) in tokens.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(tok);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// NodeType & Errors
// ---------------------------------------------------------------------------

/// Protocol v1 UI node kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NodeType {
    View = NODE_VIEW,
    Text = NODE_TEXT,
    Image = NODE_IMAGE,
    Surface = NODE_SURFACE,
}

impl NodeType {
    #[inline]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            NODE_VIEW => Some(Self::View),
            NODE_TEXT => Some(Self::Text),
            NODE_IMAGE => Some(Self::Image),
            NODE_SURFACE => Some(Self::Surface),
            _ => None,
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::View => "View",
            Self::Text => "Text",
            Self::Image => "Image",
            Self::Surface => "Surface",
        }
    }
}

/// Errors produced by [`UiBackend`] scene operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiHostError {
    /// Node handle is `0`, out of range, never created, or already destroyed.
    InvalidNode(u32),
    /// Node type code is outside `0..=3`.
    InvalidNodeType(u8),
    /// Root node `1` cannot be destroyed, detached, or inserted under another node.
    CannotMutateRoot,
    /// `anchor` is non-zero and is not currently a direct child of `parent`.
    InvalidAnchor { parent: u32, anchor: u32 },
    /// `child` is not currently a direct child of `parent`.
    NotAChild { parent: u32, child: u32 },
    /// Inserting `child` under `parent` would create an ancestor cycle.
    CycleDetected { parent: u32, child: u32 },
    /// Explicit node creation requested an ID that is already alive or reserved.
    DuplicateNodeId(u32),
    /// Style buffer is malformed (missing `DCST` magic header or truncated).
    InvalidStyleTable,
    /// Command buffer contains an unknown opcode or truncated operands.
    MalformedCommandBuffer { offset: usize, opcode: i32 },
    /// UTF-8 payload in a command buffer was invalid.
    InvalidCommandUtf8 { offset: usize },
}

impl fmt::Display for UiHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidNode(id) => write!(f, "invalid or destroyed UI node handle {id}"),
            Self::InvalidNodeType(kind) => {
                write!(f, "invalid UI node type {kind} (expected 0..=3)")
            }
            Self::CannotMutateRoot => write!(f, "cannot destroy, detach, or reparent root node 1"),
            Self::InvalidAnchor { parent, anchor } => {
                write!(f, "anchor node {anchor} is not a child of parent {parent}")
            }
            Self::NotAChild { parent, child } => {
                write!(f, "node {child} is not a child of parent {parent}")
            }
            Self::CycleDetected { parent, child } => {
                write!(
                    f,
                    "inserting node {child} under {parent} would create a cycle"
                )
            }
            Self::DuplicateNodeId(id) => {
                write!(
                    f,
                    "cannot create UI node with duplicate or reserved id {id}"
                )
            }
            Self::InvalidStyleTable => write!(f, "invalid DCST style table buffer"),
            Self::MalformedCommandBuffer { offset, opcode } => {
                write!(
                    f,
                    "malformed UI command buffer at word {offset} (opcode {opcode})"
                )
            }
            Self::InvalidCommandUtf8 { offset } => {
                write!(
                    f,
                    "invalid UTF-8 text in UI command buffer at word {offset}"
                )
            }
        }
    }
}

impl core::error::Error for UiHostError {}

// ---------------------------------------------------------------------------
// UiBackend Trait
// ---------------------------------------------------------------------------

/// Host-side scene backend for the Perceus-UI Linear Application Protocol v1.
pub trait UiBackend {
    /// Creates a detached node of `node_type` (`0 = View`, `1 = Text`,
    /// `2 = Image`, `3 = Surface`) and returns a positive integer handle `>= 2`.
    fn create_node(&mut self, node_type: u8) -> u32;

    /// Creates a detached node with a caller-specified handle `id >= 2` (used by
    /// batched command-buffer flushing).
    fn create_node_with_id(&mut self, id: u32, node_type: u8) -> Result<(), UiHostError>;

    /// Destroys `id` and its entire subtree. Cannot destroy root `1`.
    fn destroy_node(&mut self, id: u32) -> Result<(), UiHostError>;

    /// Inserts or moves `child` under `parent` right before `anchor`
    /// (`anchor == 0` appends at the end of `parent`'s children).
    fn insert_before(&mut self, parent: u32, child: u32, anchor: u32) -> Result<(), UiHostError>;

    /// Detaches `child` from `parent` while keeping `child` and its subtree
    /// alive for later re-insertion (`keepAlive`).
    fn remove_child(&mut self, parent: u32, child: u32) -> Result<(), UiHostError>;

    /// Applies style record `style_id` to `id` (`-1` clears).
    fn set_style(&mut self, id: u32, style_id: i32) -> Result<(), UiHostError>;

    /// Sets numeric property `prop_id` on `id` (colors and enums travel as integer bits).
    fn set_prop(&mut self, id: u32, prop_id: u16, value: f64) -> Result<(), UiHostError>;

    /// Animates numeric property `prop_id` on `id` toward `to` over `dur_ms` with `easing` and
    /// `delay_ms` (PocketJS `OP.animate`), returning an animation handle (`>= 0`, or `< 0` when
    /// the host declines to animate and expects a `set_prop` fallback).
    ///
    /// Headless backends settle immediately to `to` via [`UiBackend::set_prop`].
    fn animate(
        &mut self,
        id: u32,
        prop_id: u16,
        to: f64,
        _dur_ms: u32,
        _easing: u8,
        _delay_ms: u32,
    ) -> Result<i32, UiHostError> {
        self.set_prop(id, prop_id, to)?;
        Ok(1)
    }

    /// Cancels an active property animation handle returned by [`UiBackend::animate`]
    /// (PocketJS `OP.cancelAnim`).
    fn cancel_anim(&mut self, _anim_id: i32) -> Result<(), UiHostError> {
        Ok(())
    }

    /// Sets the text content of `id`.
    fn set_text(&mut self, id: u32, text: &str) -> Result<(), UiHostError>;

    /// Alias for [`UiBackend::set_text`] matching PocketJS's `ui.replaceText`.
    fn replace_text(&mut self, id: u32, text: &str) -> Result<(), UiHostError> {
        self.set_text(id, text)
    }

    /// Binds texture handle `texture` on `id` (negative handles clear to `-1`).
    fn set_image(&mut self, id: u32, texture: i32) -> Result<(), UiHostError>;

    /// Binds an indexed 2D textured triangle mesh on `id` (PocketJS `OP.setMesh`).
    ///
    /// Passing a negative `texture` handle or an empty `data` slice clears any
    /// attached mesh on `id`. Binary payload format (little-endian):
    /// 8-byte header (`u16 vcount`, `u16 icount`, `u32 reserved`), followed by
    /// `vcount * 16` vertex bytes (`f32 x, y, u, v`) and `icount * 2` index bytes (`u16`).
    fn set_mesh(&mut self, _id: u32, _texture: i32, _data: &[u8]) -> Result<(), UiHostError> {
        Ok(())
    }

    /// Switches native focus state to `id` (`0` clears focus).
    fn set_focus(&mut self, id: u32) -> Result<(), UiHostError>;

    /// Switches native active variant on `id`.
    fn set_active(&mut self, id: u32, on: bool) -> Result<(), UiHostError>;

    /// Attaches an optional developer/test `debugName` to `id`.
    fn set_debug_name(&mut self, id: u32, _name: &str) -> Result<(), UiHostError> {
        let _ = id;
        Ok(())
    }

    /// Sets explicit layout bounds `(x, y, w, h)` on `id` for layout read-back
    /// and hit testing.
    fn set_node_bounds(&mut self, id: u32, x: i32, y: i32, w: i32, h: i32);

    /// Returns `(x, y, w, h)` for `id`, using explicit bounds if set or
    /// deterministic stacked layout defaults when mounted under root `1`.
    fn get_node_bounds(&self, id: u32) -> Option<(i32, i32, i32, i32)>;

    /// Hit-tests `(x, y)` back-to-front across the mounted tree rooted at `1`
    /// (`0` when nothing is hit).
    fn hit_test(&self, x: i32, y: i32) -> u32;

    /// Bounding-box hit query back-to-front across the mounted tree (`0` when
    /// nothing is hit).
    fn hit_test_bounds(&self, x: i32, y: i32) -> u32;

    /// Deterministic text width calculation from character count and font slot.
    fn measure_text(&self, text: &str, font_slot: u16) -> f64 {
        deterministic_measure_text(text, font_slot)
    }

    /// Loads a `DCST` binary style table.
    fn load_styles(&mut self, dcst_bytes: &[u8]) -> Result<(), UiHostError>;

    /// Interns a space-separated class string into a stable style record id
    /// (`-1` for empty whitespace).
    fn intern_style_class(&mut self, class_str: &str) -> i32;

    /// Updates logical viewport dimensions used for default root layout bounds.
    fn set_viewport(&mut self, _w: i32, _h: i32) {}

    /// Executes a batch of numeric commands encoded in an `Int32Array` slice,
    /// returning the number of commands executed.
    fn flush_command_buffer(&mut self, words: &[i32]) -> Result<u32, UiHostError> {
        let mut cursor = 0usize;
        let mut executed = 0u32;
        while cursor < words.len() {
            let op_offset = cursor;
            let opcode = words[cursor];
            cursor += 1;
            match opcode {
                CMD_NOP => {}
                CMD_CREATE_NODE => {
                    if cursor >= words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let raw_type = words[cursor];
                    cursor += 1;
                    let kind = u8::try_from(raw_type)
                        .ok()
                        .filter(|&k| NodeType::from_u8(k).is_some())
                        .ok_or(UiHostError::InvalidNodeType(raw_type as u8))?;
                    let _ = self.create_node(kind);
                    executed += 1;
                }
                CMD_CREATE_NODE_WITH_ID => {
                    if cursor + 2 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let raw_id = words[cursor];
                    let raw_type = words[cursor + 1];
                    cursor += 2;
                    let id = u32::try_from(raw_id)
                        .map_err(|_| UiHostError::InvalidNode(raw_id as u32))?;
                    let kind = u8::try_from(raw_type)
                        .map_err(|_| UiHostError::InvalidNodeType(raw_type as u8))?;
                    self.create_node_with_id(id, kind)?;
                    executed += 1;
                }
                CMD_DESTROY_NODE => {
                    if cursor >= words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    cursor += 1;
                    self.destroy_node(id)?;
                    executed += 1;
                }
                CMD_INSERT_BEFORE => {
                    if cursor + 3 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let parent = words[cursor] as u32;
                    let child = words[cursor + 1] as u32;
                    let anchor = words[cursor + 2] as u32;
                    cursor += 3;
                    self.insert_before(parent, child, anchor)?;
                    executed += 1;
                }
                CMD_REMOVE_CHILD => {
                    if cursor + 2 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let parent = words[cursor] as u32;
                    let child = words[cursor + 1] as u32;
                    cursor += 2;
                    self.remove_child(parent, child)?;
                    executed += 1;
                }
                CMD_SET_STYLE => {
                    if cursor + 2 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    let style_id = words[cursor + 1];
                    cursor += 2;
                    self.set_style(id, style_id)?;
                    executed += 1;
                }
                CMD_SET_PROP_BITS => {
                    if cursor + 4 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    let raw_prop = words[cursor + 1];
                    let lo = words[cursor + 2] as u32;
                    let hi = words[cursor + 3] as u32;
                    cursor += 4;
                    let prop_id = u16::try_from(raw_prop).map_err(|_| {
                        UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        }
                    })?;
                    let bits = (u64::from(hi) << 32) | u64::from(lo);
                    self.set_prop(id, prop_id, f64::from_bits(bits))?;
                    executed += 1;
                }
                CMD_SET_PROP_INT => {
                    if cursor + 3 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    let raw_prop = words[cursor + 1];
                    let val = words[cursor + 2];
                    cursor += 3;
                    let prop_id = u16::try_from(raw_prop).map_err(|_| {
                        UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        }
                    })?;
                    self.set_prop(id, prop_id, f64::from(val))?;
                    executed += 1;
                }
                CMD_SET_IMAGE => {
                    if cursor + 2 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    let texture = words[cursor + 1];
                    cursor += 2;
                    self.set_image(id, texture)?;
                    executed += 1;
                }
                CMD_SET_FOCUS => {
                    if cursor >= words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    cursor += 1;
                    self.set_focus(id)?;
                    executed += 1;
                }
                CMD_SET_ACTIVE => {
                    if cursor + 2 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    let on = words[cursor + 1] != 0;
                    cursor += 2;
                    self.set_active(id, on)?;
                    executed += 1;
                }
                CMD_SET_NODE_BOUNDS => {
                    if cursor + 5 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    let x = words[cursor + 1];
                    let y = words[cursor + 2];
                    let w = words[cursor + 3];
                    let h = words[cursor + 4];
                    cursor += 5;
                    self.set_node_bounds(id, x, y, w, h);
                    executed += 1;
                }
                CMD_SET_TEXT_UTF8 => {
                    if cursor + 2 > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let id = words[cursor] as u32;
                    let raw_len = words[cursor + 1];
                    cursor += 2;
                    let byte_len = usize::try_from(raw_len).map_err(|_| {
                        UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        }
                    })?;
                    let word_count = byte_len.div_ceil(4);
                    if cursor + word_count > words.len() {
                        return Err(UiHostError::MalformedCommandBuffer {
                            offset: op_offset,
                            opcode,
                        });
                    }
                    let mut utf8 = Vec::with_capacity(byte_len);
                    for i in 0..word_count {
                        let bytes = words[cursor + i].to_le_bytes();
                        let take = (byte_len - i * 4).min(4);
                        utf8.extend_from_slice(&bytes[..take]);
                    }
                    cursor += word_count;
                    let text = core::str::from_utf8(&utf8)
                        .map_err(|_| UiHostError::InvalidCommandUtf8 { offset: op_offset })?;
                    self.set_text(id, text)?;
                    executed += 1;
                }
                _ => {
                    return Err(UiHostError::MalformedCommandBuffer {
                        offset: op_offset,
                        opcode,
                    });
                }
            }
        }
        Ok(executed)
    }

    /// Deterministic 64-bit FNV-1a checksum over the mounted scene tree rooted
    /// at node `1`.
    fn scene_checksum(&self) -> u64;

    /// Total logical host mutations recorded since creation or last reset.
    fn host_op_count(&self) -> u64;

    /// Resets [`UiBackend::host_op_count`] to `0`.
    fn reset_host_op_count(&mut self);

    /// Resets all allocated scene nodes back to an empty root node `1` while
    /// retaining pre-allocated arena/table capacity and loaded style tables.
    fn reset_scene(&mut self);
}

#[inline]
fn encode_handle(generation: u16, slot: u32) -> u32 {
    ((u32::from(generation & GEN_MASK)) << SLOT_BITS) | (slot & SLOT_MASK)
}

#[inline]
fn decode_handle(id: u32) -> Option<(u16, usize)> {
    if id == 0 || id > i32::MAX as u32 {
        return None;
    }
    let slot = (id & SLOT_MASK) as usize;
    if slot == 0 {
        return None;
    }
    let generation = ((id >> SLOT_BITS) as u16) & GEN_MASK;
    Some((generation, slot))
}

#[inline]
fn child_stacked_box(
    parent_box: (i32, i32, i32, i32),
    prefix_weight: i32,
    child_weight: i32,
    total_weight: i32,
) -> (i32, i32, i32, i32) {
    let (px, py, pw, ph) = parent_box;
    let total = total_weight.max(1);
    if i64::from(total) * i64::from(DEFAULT_ROW_HEIGHT) <= i64::from(ph) {
        (
            px,
            py + prefix_weight * DEFAULT_ROW_HEIGHT,
            pw,
            child_weight.max(1) * DEFAULT_ROW_HEIGHT,
        )
    } else {
        let y0 = py + ((i64::from(prefix_weight) * i64::from(ph)) / i64::from(total)) as i32;
        let y1 = py
            + ((i64::from(prefix_weight + child_weight) * i64::from(ph)) / i64::from(total)) as i32;
        (px, y0, pw, (y1 - y0).max(1))
    }
}

#[inline]
fn point_in_box(x: i32, y: i32, bounds: (i32, i32, i32, i32)) -> bool {
    let (bx, by, bw, bh) = bounds;
    bw > 0 && bh > 0 && x >= bx && x < bx.saturating_add(bw) && y >= by && y < by.saturating_add(bh)
}

// ---------------------------------------------------------------------------
// TreeUiHost
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct TreeNode {
    alive: bool,
    generation: u16,
    node_type: u8,
    parent: u32,
    children: Vec<u32>,
    style_id: i32,
    props: BTreeMap<u16, f64>,
    text: String,
    image: i32,
    mesh_texture: i32,
    mesh_len: u32,
    mesh_hash: u64,
    active: bool,
    explicit_bounds: Option<(i32, i32, i32, i32)>,
    debug_name: Option<String>,
}

impl TreeNode {
    fn dead(generation: u16) -> Self {
        Self {
            alive: false,
            generation,
            node_type: NODE_VIEW,
            parent: 0,
            children: Vec::new(),
            style_id: -1,
            props: BTreeMap::new(),
            text: String::new(),
            image: -1,
            mesh_texture: -1,
            mesh_len: 0,
            mesh_hash: 0,
            active: false,
            explicit_bounds: None,
            debug_name: None,
        }
    }

    fn live(generation: u16, node_type: u8) -> Self {
        Self {
            alive: true,
            generation,
            node_type,
            parent: 0,
            children: Vec::new(),
            style_id: -1,
            props: BTreeMap::new(),
            text: String::new(),
            image: -1,
            mesh_texture: -1,
            mesh_len: 0,
            mesh_hash: 0,
            active: false,
            explicit_bounds: None,
            debug_name: None,
        }
    }
}

/// Retained node-tree headless host with strict handle, parent-child, anchor,
/// and cycle validation, `keepAlive` detached subtrees, `debugName` queries,
/// and deterministic stacked fallback layout.
#[derive(Clone, Debug)]
pub struct TreeUiHost {
    nodes: Vec<TreeNode>,
    free_slots: Vec<u32>,
    focused: u32,
    viewport: (i32, i32),
    styles_table: Option<Vec<u8>>,
    interned_styles: BTreeMap<String, i32>,
    next_style_id: i32,
    op_count: u64,
}

impl Default for TreeUiHost {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeUiHost {
    /// Creates a new [`TreeUiHost`] with root node `1` (`View`) mounted at
    /// default 466x466 viewport dimensions.
    pub fn new() -> Self {
        Self::with_viewport(DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H)
    }

    /// Creates a new [`TreeUiHost`] with custom logical viewport dimensions.
    pub fn with_viewport(w: i32, h: i32) -> Self {
        let nodes = vec![
            TreeNode::dead(0),            // slot 0: sentinel
            TreeNode::live(0, NODE_VIEW), // slot 1: root (id = 1)
        ];
        Self {
            nodes,
            free_slots: Vec::new(),
            focused: 0,
            viewport: (w, h),
            styles_table: None,
            interned_styles: BTreeMap::new(),
            next_style_id: 0,
            op_count: 0,
        }
    }

    #[inline]
    pub fn viewport(&self) -> (i32, i32) {
        self.viewport
    }

    #[inline]
    pub fn focused_node(&self) -> u32 {
        self.focused
    }

    #[inline]
    pub fn loaded_styles(&self) -> Option<&[u8]> {
        self.styles_table.as_deref()
    }

    #[inline]
    fn resolve_slot(&self, id: u32) -> Result<usize, UiHostError> {
        let Some((generation, slot)) = decode_handle(id) else {
            return Err(UiHostError::InvalidNode(id));
        };
        match self.nodes.get(slot) {
            Some(node) if node.alive && node.generation == generation => Ok(slot),
            _ => Err(UiHostError::InvalidNode(id)),
        }
    }

    /// True if `id` currently refers to a live (mounted or detached) node.
    pub fn is_alive(&self, id: u32) -> bool {
        self.resolve_slot(id).is_ok()
    }

    /// True if `id` is alive and connected to root node `1`.
    pub fn is_mounted(&self, id: u32) -> bool {
        let Ok(mut slot) = self.resolve_slot(id) else {
            return false;
        };
        loop {
            if slot == ROOT_NODE_ID as usize {
                return true;
            }
            let parent_id = self.nodes[slot].parent;
            if parent_id == 0 {
                return false;
            }
            let Ok(parent_slot) = self.resolve_slot(parent_id) else {
                return false;
            };
            slot = parent_slot;
        }
    }

    /// Number of alive nodes (including root `1` and any detached `keepAlive` subtrees).
    pub fn live_node_count(&self) -> usize {
        self.nodes.iter().skip(1).filter(|n| n.alive).count()
    }

    /// Number of nodes mounted in the visible tree rooted at `1`.
    pub fn mounted_node_count(&self) -> usize {
        self.count_subtree(ROOT_NODE_ID as usize)
    }

    fn count_subtree(&self, slot: usize) -> usize {
        let mut total = 1usize;
        for &child_id in &self.nodes[slot].children {
            if let Ok(child_slot) = self.resolve_slot(child_id) {
                total += self.count_subtree(child_slot);
            }
        }
        total
    }

    pub fn node_type(&self, id: u32) -> Option<NodeType> {
        let slot = self.resolve_slot(id).ok()?;
        NodeType::from_u8(self.nodes[slot].node_type)
    }

    pub fn parent_of(&self, id: u32) -> Option<u32> {
        let slot = self.resolve_slot(id).ok()?;
        let p = self.nodes[slot].parent;
        (p != 0).then_some(p)
    }

    pub fn children_of(&self, id: u32) -> Option<&[u32]> {
        let slot = self.resolve_slot(id).ok()?;
        Some(&self.nodes[slot].children)
    }

    pub fn style_of(&self, id: u32) -> Option<i32> {
        let slot = self.resolve_slot(id).ok()?;
        Some(self.nodes[slot].style_id)
    }

    pub fn prop_of(&self, id: u32, prop_id: u16) -> Option<f64> {
        let slot = self.resolve_slot(id).ok()?;
        self.nodes[slot].props.get(&prop_id).copied()
    }

    pub fn text_of(&self, id: u32) -> Option<&str> {
        let slot = self.resolve_slot(id).ok()?;
        Some(&self.nodes[slot].text)
    }

    pub fn image_of(&self, id: u32) -> Option<i32> {
        let slot = self.resolve_slot(id).ok()?;
        Some(self.nodes[slot].image)
    }

    pub fn is_active(&self, id: u32) -> bool {
        self.resolve_slot(id)
            .map(|slot| self.nodes[slot].active)
            .unwrap_or(false)
    }

    pub fn debug_name(&self, id: u32) -> Option<&str> {
        let slot = self.resolve_slot(id).ok()?;
        self.nodes[slot].debug_name.as_deref()
    }

    /// Finds all mounted nodes in pre-order whose text contains `needle`
    /// (for empty `needle`, matches empty `Text` nodes).
    pub fn find_by_text(&self, needle: &str) -> Vec<u32> {
        let mut out = Vec::new();
        self.find_by_text_dfs(ROOT_NODE_ID, needle, &mut out);
        out
    }

    fn find_by_text_dfs(&self, id: u32, needle: &str, out: &mut Vec<u32>) {
        let Ok(slot) = self.resolve_slot(id) else {
            return;
        };
        let node = &self.nodes[slot];
        let matched = if needle.is_empty() {
            node.node_type == NODE_TEXT && node.text.is_empty()
        } else {
            !node.text.is_empty() && node.text.contains(needle)
        };
        if matched {
            out.push(id);
        }
        for &child_id in &node.children {
            self.find_by_text_dfs(child_id, needle, out);
        }
    }

    /// Finds the first mounted node in pre-order carrying `debugName == name`.
    pub fn find_by_debug_name(&self, name: &str) -> Option<u32> {
        self.find_by_debug_name_dfs(ROOT_NODE_ID, name)
    }

    fn find_by_debug_name_dfs(&self, id: u32, name: &str) -> Option<u32> {
        let slot = self.resolve_slot(id).ok()?;
        let node = &self.nodes[slot];
        if node.debug_name.as_deref() == Some(name) {
            return Some(id);
        }
        for &child_id in &node.children {
            if let Some(found) = self.find_by_debug_name_dfs(child_id, name) {
                return Some(found);
            }
        }
        None
    }

    /// Resolves a test `.press(target)` query by `debugName` first, then exact
    /// text, then substring text, returning `(target_node_id, center_x, center_y)`.
    pub fn locate_press_target(&self, query: &str) -> Option<(u32, i32, i32)> {
        let target_id = self
            .find_by_debug_name(query)
            .or_else(|| {
                self.find_by_text(query)
                    .into_iter()
                    .find(|&id| self.text_of(id) == Some(query))
            })
            .or_else(|| self.find_by_text(query).into_iter().next())?;
        let (x, y, w, h) = self.get_node_bounds(target_id)?;
        Some((target_id, x + w / 2, y + h / 2))
    }

    /// Collects all non-empty text strings across the mounted scene tree in
    /// pre-order, separated by `'\n'`.
    pub fn collect_visible_text(&self) -> String {
        let mut out = String::new();
        self.collect_text_dfs(ROOT_NODE_ID, &mut out);
        out
    }

    fn collect_text_dfs(&self, id: u32, out: &mut String) {
        let Ok(slot) = self.resolve_slot(id) else {
            return;
        };
        let node = &self.nodes[slot];
        if !node.text.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&node.text);
        }
        for &child_id in &node.children {
            self.collect_text_dfs(child_id, out);
        }
    }

    /// Formats a human-readable indented tree dump of the mounted scene rooted
    /// at node `1`.
    pub fn dump_tree(&self) -> String {
        let mut out = String::new();
        self.dump_tree_dfs(ROOT_NODE_ID, 0, &mut out);
        out
    }

    fn dump_tree_dfs(&self, id: u32, depth: usize, out: &mut String) {
        use core::fmt::Write;
        let Ok(slot) = self.resolve_slot(id) else {
            return;
        };
        let node = &self.nodes[slot];
        for _ in 0..depth {
            out.push_str("  ");
        }
        let kind_name = NodeType::from_u8(node.node_type).map_or("Unknown", NodeType::name);
        let _ = write!(out, "[{id}] {kind_name}");
        if node.style_id != -1 {
            let _ = write!(out, " style={}", node.style_id);
        }
        if !node.props.is_empty() {
            out.push_str(" props={");
            for (idx, (&k, &v)) in node.props.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{k}:{v}");
            }
            out.push('}');
        }
        if !node.text.is_empty() {
            let _ = write!(out, " text={:?}", node.text);
        }
        if node.image != -1 {
            let _ = write!(out, " image={}", node.image);
        }
        if self.focused == id {
            out.push_str(" +focus");
        }
        if node.active {
            out.push_str(" +active");
        }
        if let Some(name) = &node.debug_name {
            let _ = write!(out, " debug={name:?}");
        }
        out.push('\n');
        for &child_id in &node.children {
            self.dump_tree_dfs(child_id, depth + 1, out);
        }
    }

    fn destroy_subtree_post_order(&mut self, id: u32) {
        let Ok(slot) = self.resolve_slot(id) else {
            return;
        };
        let children = core::mem::take(&mut self.nodes[slot].children);
        for child_id in children {
            self.destroy_subtree_post_order(child_id);
        }
        if self.focused == id {
            self.focused = 0;
        }
        let next_gen = (self.nodes[slot].generation.wrapping_add(1)) & GEN_MASK;
        self.nodes[slot] = TreeNode::dead(next_gen);
        self.free_slots.push(slot as u32);
    }

    fn leaf_weight(&self, slot: usize) -> i32 {
        let children = &self.nodes[slot].children;
        if children.is_empty() {
            return 1;
        }
        let mut sum = 0i32;
        for &cid in children {
            if let Ok(cslot) = self.resolve_slot(cid) {
                sum = sum.saturating_add(self.leaf_weight(cslot));
            }
        }
        sum.max(1)
    }

    fn root_bounds(&self) -> (i32, i32, i32, i32) {
        self.nodes[ROOT_NODE_ID as usize]
            .explicit_bounds
            .unwrap_or((0, 0, self.viewport.0, self.viewport.1))
    }

    fn find_mounted_bounds(
        &self,
        cur_id: u32,
        cur_box: (i32, i32, i32, i32),
        target_id: u32,
    ) -> Option<(i32, i32, i32, i32)> {
        if cur_id == target_id {
            return Some(cur_box);
        }
        let slot = self.resolve_slot(cur_id).ok()?;
        let children = &self.nodes[slot].children;
        if children.is_empty() {
            return None;
        }
        let mut weights = Vec::with_capacity(children.len());
        let mut total_weight = 0i32;
        for &cid in children {
            let w = self
                .resolve_slot(cid)
                .map(|s| self.leaf_weight(s))
                .unwrap_or(1);
            weights.push(w);
            total_weight = total_weight.saturating_add(w);
        }
        let mut prefix = 0i32;
        for (idx, &cid) in children.iter().enumerate() {
            let cw = weights[idx];
            let Ok(cslot) = self.resolve_slot(cid) else {
                prefix = prefix.saturating_add(cw);
                continue;
            };
            let cbox = self.nodes[cslot]
                .explicit_bounds
                .unwrap_or_else(|| child_stacked_box(cur_box, prefix, cw, total_weight));
            if let Some(found) = self.find_mounted_bounds(cid, cbox, target_id) {
                return Some(found);
            }
            prefix = prefix.saturating_add(cw);
        }
        None
    }

    fn hit_test_dfs(&self, cur_id: u32, cur_box: (i32, i32, i32, i32), x: i32, y: i32) -> u32 {
        let Ok(slot) = self.resolve_slot(cur_id) else {
            return 0;
        };
        let children = &self.nodes[slot].children;
        if !children.is_empty() {
            let mut weights = Vec::with_capacity(children.len());
            let mut total_weight = 0i32;
            for &cid in children {
                let w = self
                    .resolve_slot(cid)
                    .map(|s| self.leaf_weight(s))
                    .unwrap_or(1);
                weights.push(w);
                total_weight = total_weight.saturating_add(w);
            }
            let mut prefixes = Vec::with_capacity(children.len());
            let mut running = 0i32;
            for &w in &weights {
                prefixes.push(running);
                running = running.saturating_add(w);
            }
            for idx in (0..children.len()).rev() {
                let cid = children[idx];
                let Ok(cslot) = self.resolve_slot(cid) else {
                    continue;
                };
                let cbox = self.nodes[cslot].explicit_bounds.unwrap_or_else(|| {
                    child_stacked_box(cur_box, prefixes[idx], weights[idx], total_weight)
                });
                let hit = self.hit_test_dfs(cid, cbox, x, y);
                if hit != 0 {
                    return hit;
                }
            }
        }
        if point_in_box(x, y, cur_box) {
            cur_id
        } else {
            0
        }
    }

    fn hash_subtree(&self, id: u32, hash: &mut u64) {
        let Ok(slot) = self.resolve_slot(id) else {
            return;
        };
        let node = &self.nodes[slot];
        fnv1a_byte(hash, 0x01);
        fnv1a_byte(hash, node.node_type);
        fnv1a_bytes(hash, &node.style_id.to_le_bytes());
        fnv1a_bytes(hash, &(node.props.len() as u32).to_le_bytes());
        for (&prop_id, &val) in &node.props {
            fnv1a_bytes(hash, &prop_id.to_le_bytes());
            fnv1a_bytes(hash, &canonical_f64_bits(val).to_le_bytes());
        }
        fnv1a_bytes(hash, &(node.text.len() as u32).to_le_bytes());
        fnv1a_bytes(hash, node.text.as_bytes());
        fnv1a_bytes(hash, &node.image.to_le_bytes());
        let state_bits = u8::from(self.focused == id) | (u8::from(node.active) << 1);
        fnv1a_byte(hash, state_bits);
        if node.mesh_texture >= 0 || node.mesh_len != 0 {
            fnv1a_byte(hash, 0x02);
            fnv1a_bytes(hash, &node.mesh_texture.to_le_bytes());
            fnv1a_bytes(hash, &node.mesh_len.to_le_bytes());
            fnv1a_bytes(hash, &node.mesh_hash.to_le_bytes());
        }
        for &child_id in &node.children {
            self.hash_subtree(child_id, hash);
        }
        fnv1a_byte(hash, 0xFF);
    }

    /// Formats the mounted scene tree rooted at node `1` for differential diagnostics.
    #[must_use]
    pub fn debug_dump(&self) -> String {
        let mut out = String::new();
        self.dump_subtree(ROOT_NODE_ID, 0, &mut out);
        out
    }

    fn dump_subtree(&self, id: u32, depth: usize, out: &mut String) {
        let Ok(slot) = self.resolve_slot(id) else {
            return;
        };
        let node = &self.nodes[slot];
        for _ in 0..depth {
            out.push_str("  ");
        }
        let _ = core::fmt::Write::write_fmt(
            out,
            format_args!(
                "t={} style={} img={} foc={} act={} dbg={:?} props={:?} text={:?}\n",
                node.node_type,
                node.style_id,
                node.image,
                self.focused == id,
                node.active,
                node.debug_name.as_deref().unwrap_or(""),
                node.props,
                node.text
            ),
        );
        for &child_id in &node.children {
            self.dump_subtree(child_id, depth + 1, out);
        }
    }
}

impl UiBackend for TreeUiHost {
    fn create_node(&mut self, node_type: u8) -> u32 {
        self.op_count += 1;
        while let Some(slot_u32) = self.free_slots.pop() {
            let slot = slot_u32 as usize;
            if !self.nodes[slot].alive {
                let generation = self.nodes[slot].generation;
                self.nodes[slot] = TreeNode::live(generation, node_type);
                return encode_handle(generation, slot_u32);
            }
        }
        let slot = self.nodes.len() as u32;
        self.nodes.push(TreeNode::live(0, node_type));
        encode_handle(0, slot)
    }

    fn create_node_with_id(&mut self, id: u32, node_type: u8) -> Result<(), UiHostError> {
        if NodeType::from_u8(node_type).is_none() {
            return Err(UiHostError::InvalidNodeType(node_type));
        }
        let Some((generation, slot)) = decode_handle(id) else {
            return Err(UiHostError::InvalidNode(id));
        };
        if slot <= ROOT_NODE_ID as usize {
            return Err(UiHostError::DuplicateNodeId(id));
        }
        if slot < self.nodes.len() && self.nodes[slot].alive {
            return Err(UiHostError::DuplicateNodeId(id));
        }
        self.op_count += 1;
        while self.nodes.len() <= slot {
            self.nodes.push(TreeNode::dead(0));
        }
        self.nodes[slot] = TreeNode::live(generation, node_type);
        Ok(())
    }

    fn destroy_node(&mut self, id: u32) -> Result<(), UiHostError> {
        if id == ROOT_NODE_ID {
            return Err(UiHostError::CannotMutateRoot);
        }
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        let parent_id = self.nodes[slot].parent;
        if parent_id != 0
            && let Ok(pslot) = self.resolve_slot(parent_id)
        {
            self.nodes[pslot].children.retain(|&c| c != id);
        }
        self.nodes[slot].parent = 0;
        self.destroy_subtree_post_order(id);
        Ok(())
    }

    fn insert_before(&mut self, parent: u32, child: u32, anchor: u32) -> Result<(), UiHostError> {
        if child == ROOT_NODE_ID {
            return Err(UiHostError::CannotMutateRoot);
        }
        let parent_slot = self.resolve_slot(parent)?;
        let child_slot = self.resolve_slot(child)?;
        if parent == child {
            return Err(UiHostError::CycleDetected { parent, child });
        }
        // Check ancestor chain of `parent` for `child`.
        let mut cursor = parent;
        while cursor != 0 {
            if cursor == child {
                return Err(UiHostError::CycleDetected { parent, child });
            }
            let cslot = self.resolve_slot(cursor)?;
            cursor = self.nodes[cslot].parent;
        }
        if anchor != 0 {
            let anchor_slot = self.resolve_slot(anchor)?;
            if self.nodes[anchor_slot].parent != parent {
                return Err(UiHostError::InvalidAnchor { parent, anchor });
            }
        }
        self.op_count += 1;
        if anchor == child && self.nodes[child_slot].parent == parent {
            return Ok(());
        }
        // Detach from old parent if currently attached.
        let old_parent = self.nodes[child_slot].parent;
        if old_parent != 0
            && let Ok(old_pslot) = self.resolve_slot(old_parent)
        {
            self.nodes[old_pslot].children.retain(|&c| c != child);
        }
        self.nodes[child_slot].parent = parent;
        if anchor == 0 {
            self.nodes[parent_slot].children.push(child);
        } else {
            let pos = self.nodes[parent_slot]
                .children
                .iter()
                .position(|&c| c == anchor)
                .ok_or(UiHostError::InvalidAnchor { parent, anchor })?;
            self.nodes[parent_slot].children.insert(pos, child);
        }
        Ok(())
    }

    fn remove_child(&mut self, parent: u32, child: u32) -> Result<(), UiHostError> {
        if child == ROOT_NODE_ID {
            return Err(UiHostError::CannotMutateRoot);
        }
        let parent_slot = self.resolve_slot(parent)?;
        let child_slot = self.resolve_slot(child)?;
        if self.nodes[child_slot].parent != parent {
            return Err(UiHostError::NotAChild { parent, child });
        }
        self.op_count += 1;
        self.nodes[parent_slot].children.retain(|&c| c != child);
        self.nodes[child_slot].parent = 0;
        Ok(())
    }

    fn set_style(&mut self, id: u32, style_id: i32) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.nodes[slot].style_id = if style_id < 0 { -1 } else { style_id };
        Ok(())
    }

    fn set_prop(&mut self, id: u32, prop_id: u16, value: f64) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.nodes[slot].props.insert(prop_id, value);
        Ok(())
    }

    fn set_text(&mut self, id: u32, text: &str) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.nodes[slot].text.clear();
        self.nodes[slot].text.push_str(text);
        Ok(())
    }

    fn set_image(&mut self, id: u32, texture: i32) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.nodes[slot].image = if texture < 0 { -1 } else { texture };
        Ok(())
    }

    fn set_mesh(&mut self, id: u32, texture: i32, data: &[u8]) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        let node = &mut self.nodes[slot];
        if texture < 0 || data.is_empty() {
            node.mesh_texture = -1;
            node.mesh_len = 0;
            node.mesh_hash = 0;
        } else {
            let mut h = FNV_OFFSET_BASIS;
            fnv1a_bytes(&mut h, data);
            node.mesh_texture = texture;
            node.mesh_len = data.len() as u32;
            node.mesh_hash = h;
        }
        Ok(())
    }

    fn set_focus(&mut self, id: u32) -> Result<(), UiHostError> {
        if id != 0 {
            let _ = self.resolve_slot(id)?;
        }
        self.op_count += 1;
        self.focused = id;
        Ok(())
    }

    fn set_active(&mut self, id: u32, on: bool) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.nodes[slot].active = on;
        Ok(())
    }

    fn set_debug_name(&mut self, id: u32, name: &str) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        if name.is_empty() {
            self.nodes[slot].debug_name = None;
        } else {
            self.nodes[slot].debug_name = Some(String::from(name));
        }
        Ok(())
    }

    fn set_node_bounds(&mut self, id: u32, x: i32, y: i32, w: i32, h: i32) {
        if let Ok(slot) = self.resolve_slot(id) {
            self.nodes[slot].explicit_bounds = Some((x, y, w, h));
        }
    }

    fn get_node_bounds(&self, id: u32) -> Option<(i32, i32, i32, i32)> {
        let slot = self.resolve_slot(id).ok()?;
        if let Some(bounds) = self.nodes[slot].explicit_bounds {
            return Some(bounds);
        }
        self.find_mounted_bounds(ROOT_NODE_ID, self.root_bounds(), id)
    }

    fn hit_test(&self, x: i32, y: i32) -> u32 {
        self.hit_test_dfs(ROOT_NODE_ID, self.root_bounds(), x, y)
    }

    fn hit_test_bounds(&self, x: i32, y: i32) -> u32 {
        self.hit_test_dfs(ROOT_NODE_ID, self.root_bounds(), x, y)
    }

    fn load_styles(&mut self, dcst_bytes: &[u8]) -> Result<(), UiHostError> {
        if dcst_bytes.len() < 4 || &dcst_bytes[..4] != b"DCST" {
            return Err(UiHostError::InvalidStyleTable);
        }
        self.op_count += 1;
        self.styles_table = Some(dcst_bytes.to_vec());
        Ok(())
    }

    fn intern_style_class(&mut self, class_str: &str) -> i32 {
        let Some(canonical) = canonicalize_style_classes(class_str) else {
            return -1;
        };
        if let Some(&id) = self.interned_styles.get(&canonical) {
            return id;
        }
        let id = self.next_style_id;
        self.next_style_id += 1;
        self.interned_styles.insert(canonical, id);
        id
    }

    fn set_viewport(&mut self, w: i32, h: i32) {
        self.viewport = (w, h);
    }

    fn scene_checksum(&self) -> u64 {
        let mut hash = FNV_OFFSET_BASIS;
        self.hash_subtree(ROOT_NODE_ID, &mut hash);
        hash
    }

    fn host_op_count(&self) -> u64 {
        self.op_count
    }

    fn reset_host_op_count(&mut self) {
        self.op_count = 0;
    }

    fn reset_scene(&mut self) {
        self.nodes.clear();
        self.nodes.push(TreeNode::dead(0));
        self.nodes.push(TreeNode::live(0, NODE_VIEW));
        self.free_slots.clear();
        self.focused = 0;
        self.op_count = 0;
    }
}

// ---------------------------------------------------------------------------
// FlatBufferUiHost
// ---------------------------------------------------------------------------

const INLINE_PROP_CAP: usize = 8;
const DEFAULT_FLAT_NODE_CAP: usize = 1024;
const DEFAULT_FLAT_TEXT_CAP: usize = 16 * 1024;
const MIN_TEXT_SLOT_RESERVE: usize = 32;

/// High-speed benchmark and steady-state headless host backed by pre-allocated
/// parallel `Vec`s, doubly-linked sibling indices, sorted inline property
/// slots, an in-place byte arena for text, and a post-order free list.
///
/// Produces the exact same node handles and 64-bit [`UiBackend::scene_checksum`]
/// as [`TreeUiHost`] while performing zero heap allocations in steady-state
/// scalar, style, prop, tree-move, and bounded text updates.
#[derive(Clone, Debug)]
pub struct FlatBufferUiHost {
    alive: Vec<u8>,
    generations: Vec<u16>,
    node_types: Vec<u8>,
    parents: Vec<u32>,
    first_child: Vec<u32>,
    last_child: Vec<u32>,
    prev_sibling: Vec<u32>,
    next_sibling: Vec<u32>,
    style_ids: Vec<i32>,
    images: Vec<i32>,
    mesh_textures: Vec<i32>,
    mesh_lens: Vec<u32>,
    mesh_hashes: Vec<u64>,
    active_flags: Vec<u8>,
    has_bounds: Vec<u8>,
    bounds: Vec<[i32; 4]>,
    prop_counts: Vec<u16>,
    inline_prop_keys: Vec<[u16; INLINE_PROP_CAP]>,
    inline_prop_vals: Vec<[f64; INLINE_PROP_CAP]>,
    overflow_props: Vec<Vec<(u16, f64)>>,
    text_arena: Vec<u8>,
    text_offsets: Vec<u32>,
    text_lens: Vec<u32>,
    text_caps: Vec<u32>,
    free_slots: Vec<u32>,
    focused_slot: u32,
    viewport: (i32, i32),
    styles_table: Vec<u8>,
    has_styles_table: bool,
    interned_styles: BTreeMap<String, i32>,
    next_style_id: i32,
    op_count: u64,
}

impl Default for FlatBufferUiHost {
    fn default() -> Self {
        Self::new()
    }
}

impl FlatBufferUiHost {
    /// Creates a [`FlatBufferUiHost`] pre-allocated for 1,024 nodes and 16 KiB
    /// of text arena storage.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_FLAT_NODE_CAP, DEFAULT_FLAT_TEXT_CAP)
    }

    /// Creates a [`FlatBufferUiHost`] with pre-allocated parallel slot and text
    /// arena capacities.
    pub fn with_capacity(node_capacity: usize, text_arena_capacity: usize) -> Self {
        let cap = node_capacity.max(4);
        let mut host = Self {
            alive: Vec::with_capacity(cap),
            generations: Vec::with_capacity(cap),
            node_types: Vec::with_capacity(cap),
            parents: Vec::with_capacity(cap),
            first_child: Vec::with_capacity(cap),
            last_child: Vec::with_capacity(cap),
            prev_sibling: Vec::with_capacity(cap),
            next_sibling: Vec::with_capacity(cap),
            style_ids: Vec::with_capacity(cap),
            images: Vec::with_capacity(cap),
            mesh_textures: Vec::with_capacity(cap),
            mesh_lens: Vec::with_capacity(cap),
            mesh_hashes: Vec::with_capacity(cap),
            active_flags: Vec::with_capacity(cap),
            has_bounds: Vec::with_capacity(cap),
            bounds: Vec::with_capacity(cap),
            prop_counts: Vec::with_capacity(cap),
            inline_prop_keys: Vec::with_capacity(cap),
            inline_prop_vals: Vec::with_capacity(cap),
            overflow_props: Vec::with_capacity(cap),
            text_arena: Vec::with_capacity(text_arena_capacity),
            text_offsets: Vec::with_capacity(cap),
            text_lens: Vec::with_capacity(cap),
            text_caps: Vec::with_capacity(cap),
            free_slots: Vec::with_capacity(cap),
            focused_slot: 0,
            viewport: (DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H),
            styles_table: Vec::new(),
            has_styles_table: false,
            interned_styles: BTreeMap::new(),
            next_style_id: 0,
            op_count: 0,
        };
        // Slot 0: dead sentinel.
        host.push_raw_slot(false, 0, NODE_VIEW);
        // Slot 1: root node `1`.
        host.push_raw_slot(true, 0, NODE_VIEW);
        host
    }

    #[inline]
    pub fn viewport(&self) -> (i32, i32) {
        self.viewport
    }

    /// Returns the number of live nodes currently in the host.
    pub fn live_node_count(&self) -> usize {
        self.alive.iter().skip(1).filter(|&&a| a != 0).count()
    }

    /// Snapshot of internal buffer pointers and capacities for zero-allocation
    /// verification in tests and benchmarks.
    pub fn buffer_allocation_fingerprint(&self) -> (usize, usize, usize, usize) {
        (
            self.style_ids.as_ptr() as usize,
            self.style_ids.capacity(),
            self.text_arena.as_ptr() as usize,
            self.text_arena.capacity(),
        )
    }

    fn push_raw_slot(&mut self, is_alive: bool, generation: u16, node_type: u8) {
        self.alive.push(u8::from(is_alive));
        self.generations.push(generation);
        self.node_types.push(node_type);
        self.parents.push(0);
        self.first_child.push(0);
        self.last_child.push(0);
        self.prev_sibling.push(0);
        self.next_sibling.push(0);
        self.style_ids.push(-1);
        self.images.push(-1);
        self.mesh_textures.push(-1);
        self.mesh_lens.push(0);
        self.mesh_hashes.push(0);
        self.active_flags.push(0);
        self.has_bounds.push(0);
        self.bounds.push([0; 4]);
        self.prop_counts.push(0);
        self.inline_prop_keys.push([0; INLINE_PROP_CAP]);
        self.inline_prop_vals.push([0.0; INLINE_PROP_CAP]);
        self.overflow_props.push(Vec::new());
        self.text_offsets.push(0);
        self.text_lens.push(0);
        self.text_caps.push(0);
    }

    #[inline]
    fn reset_slot_for_live(&mut self, slot: usize, generation: u16, node_type: u8) {
        self.alive[slot] = 1;
        self.generations[slot] = generation;
        self.node_types[slot] = node_type;
        self.parents[slot] = 0;
        self.first_child[slot] = 0;
        self.last_child[slot] = 0;
        self.prev_sibling[slot] = 0;
        self.next_sibling[slot] = 0;
        self.style_ids[slot] = -1;
        self.images[slot] = -1;
        self.mesh_textures[slot] = -1;
        self.mesh_lens[slot] = 0;
        self.mesh_hashes[slot] = 0;
        self.active_flags[slot] = 0;
        self.has_bounds[slot] = 0;
        self.bounds[slot] = [0; 4];
        self.prop_counts[slot] = 0;
        self.overflow_props[slot].clear();
        // Retain `text_offsets[slot]` and `text_caps[slot]` so a recycled text
        // node reuses its existing arena slice with zero growth!
        self.text_lens[slot] = 0;
    }

    #[inline]
    fn handle_for_slot(&self, slot: usize) -> u32 {
        encode_handle(self.generations[slot], slot as u32)
    }

    #[inline]
    fn resolve_slot(&self, id: u32) -> Result<usize, UiHostError> {
        let Some((generation, slot)) = decode_handle(id) else {
            return Err(UiHostError::InvalidNode(id));
        };
        if slot < self.alive.len() && self.alive[slot] != 0 && self.generations[slot] == generation
        {
            Ok(slot)
        } else {
            Err(UiHostError::InvalidNode(id))
        }
    }

    #[inline]
    fn unlink_slot(&mut self, child_slot: usize) {
        let parent_slot = self.parents[child_slot] as usize;
        if parent_slot == 0 {
            return;
        }
        let prev = self.prev_sibling[child_slot];
        let next = self.next_sibling[child_slot];
        if prev != 0 {
            self.next_sibling[prev as usize] = next;
        } else {
            self.first_child[parent_slot] = next;
        }
        if next != 0 {
            self.prev_sibling[next as usize] = prev;
        } else {
            self.last_child[parent_slot] = prev;
        }
        self.parents[child_slot] = 0;
        self.prev_sibling[child_slot] = 0;
        self.next_sibling[child_slot] = 0;
    }

    #[inline]
    fn hash_node_enter(&self, slot: usize, hash: &mut u64) {
        fnv1a_byte(hash, 0x01);
        fnv1a_byte(hash, self.node_types[slot]);
        fnv1a_bytes(hash, &self.style_ids[slot].to_le_bytes());

        let count = self.prop_counts[slot] as usize;
        fnv1a_bytes(hash, &(count as u32).to_le_bytes());
        if count <= INLINE_PROP_CAP {
            let keys = &self.inline_prop_keys[slot][..count];
            let vals = &self.inline_prop_vals[slot][..count];
            for i in 0..count {
                fnv1a_bytes(hash, &keys[i].to_le_bytes());
                fnv1a_bytes(hash, &canonical_f64_bits(vals[i]).to_le_bytes());
            }
        } else {
            for &(prop_id, val) in &self.overflow_props[slot] {
                fnv1a_bytes(hash, &prop_id.to_le_bytes());
                fnv1a_bytes(hash, &canonical_f64_bits(val).to_le_bytes());
            }
        }

        let t_off = self.text_offsets[slot] as usize;
        let t_len = self.text_lens[slot] as usize;
        fnv1a_bytes(hash, &(t_len as u32).to_le_bytes());
        if t_len > 0 {
            fnv1a_bytes(hash, &self.text_arena[t_off..t_off + t_len]);
        }

        fnv1a_bytes(hash, &self.images[slot].to_le_bytes());
        let is_focused = self.focused_slot == slot as u32;
        let is_active = self.active_flags[slot] != 0;
        let state_bits = u8::from(is_focused) | (u8::from(is_active) << 1);
        fnv1a_byte(hash, state_bits);
        let mesh_tex = self.mesh_textures[slot];
        let mesh_len = self.mesh_lens[slot];
        if mesh_tex >= 0 || mesh_len != 0 {
            fnv1a_byte(hash, 0x02);
            fnv1a_bytes(hash, &mesh_tex.to_le_bytes());
            fnv1a_bytes(hash, &mesh_len.to_le_bytes());
            fnv1a_bytes(hash, &self.mesh_hashes[slot].to_le_bytes());
        }
    }

    fn leaf_weight_slot(&self, slot: usize) -> i32 {
        let mut child = self.first_child[slot] as usize;
        if child == 0 {
            return 1;
        }
        let mut sum = 0i32;
        while child != 0 {
            sum = sum.saturating_add(self.leaf_weight_slot(child));
            child = self.next_sibling[child] as usize;
        }
        sum.max(1)
    }

    fn root_bounds(&self) -> (i32, i32, i32, i32) {
        if self.has_bounds[ROOT_NODE_ID as usize] != 0 {
            let [x, y, w, h] = self.bounds[ROOT_NODE_ID as usize];
            (x, y, w, h)
        } else {
            (0, 0, self.viewport.0, self.viewport.1)
        }
    }

    fn find_mounted_bounds_slot(
        &self,
        cur_slot: usize,
        cur_box: (i32, i32, i32, i32),
        target_slot: usize,
    ) -> Option<(i32, i32, i32, i32)> {
        if cur_slot == target_slot {
            return Some(cur_box);
        }
        let first = self.first_child[cur_slot] as usize;
        if first == 0 {
            return None;
        }
        let mut total_weight = 0i32;
        let mut c = first;
        while c != 0 {
            total_weight = total_weight.saturating_add(self.leaf_weight_slot(c));
            c = self.next_sibling[c] as usize;
        }
        let mut prefix = 0i32;
        c = first;
        while c != 0 {
            let cw = self.leaf_weight_slot(c);
            let cbox = if self.has_bounds[c] != 0 {
                let [x, y, w, h] = self.bounds[c];
                (x, y, w, h)
            } else {
                child_stacked_box(cur_box, prefix, cw, total_weight)
            };
            if let Some(found) = self.find_mounted_bounds_slot(c, cbox, target_slot) {
                return Some(found);
            }
            prefix = prefix.saturating_add(cw);
            c = self.next_sibling[c] as usize;
        }
        None
    }

    fn hit_test_slot(&self, cur_slot: usize, cur_box: (i32, i32, i32, i32), x: i32, y: i32) -> u32 {
        let first = self.first_child[cur_slot] as usize;
        if first != 0 {
            let mut total_weight = 0i32;
            let mut c = first;
            while c != 0 {
                total_weight = total_weight.saturating_add(self.leaf_weight_slot(c));
                c = self.next_sibling[c] as usize;
            }
            // Walk children in reverse (`last_child` -> `prev_sibling`) for
            // back-to-front ordering without allocating any temporary Vec!
            let mut rev = self.last_child[cur_slot] as usize;
            let mut suffix_end = total_weight;
            while rev != 0 {
                let cw = self.leaf_weight_slot(rev);
                let prefix = suffix_end - cw;
                let cbox = if self.has_bounds[rev] != 0 {
                    let [bx, by, bw, bh] = self.bounds[rev];
                    (bx, by, bw, bh)
                } else {
                    child_stacked_box(cur_box, prefix, cw, total_weight)
                };
                let hit = self.hit_test_slot(rev, cbox, x, y);
                if hit != 0 {
                    return hit;
                }
                suffix_end = prefix;
                rev = self.prev_sibling[rev] as usize;
            }
        }
        if point_in_box(x, y, cur_box) {
            self.handle_for_slot(cur_slot)
        } else {
            0
        }
    }
}

impl UiBackend for FlatBufferUiHost {
    fn create_node(&mut self, node_type: u8) -> u32 {
        self.op_count += 1;
        while let Some(slot_u32) = self.free_slots.pop() {
            let slot = slot_u32 as usize;
            if self.alive[slot] == 0 {
                let generation = self.generations[slot];
                self.reset_slot_for_live(slot, generation, node_type);
                return encode_handle(generation, slot_u32);
            }
        }
        let slot = self.alive.len() as u32;
        self.push_raw_slot(true, 0, node_type);
        encode_handle(0, slot)
    }

    fn create_node_with_id(&mut self, id: u32, node_type: u8) -> Result<(), UiHostError> {
        if NodeType::from_u8(node_type).is_none() {
            return Err(UiHostError::InvalidNodeType(node_type));
        }
        let Some((generation, slot)) = decode_handle(id) else {
            return Err(UiHostError::InvalidNode(id));
        };
        if slot <= ROOT_NODE_ID as usize {
            return Err(UiHostError::DuplicateNodeId(id));
        }
        if slot < self.alive.len() && self.alive[slot] != 0 {
            return Err(UiHostError::DuplicateNodeId(id));
        }
        self.op_count += 1;
        while self.alive.len() <= slot {
            self.push_raw_slot(false, 0, NODE_VIEW);
        }
        self.reset_slot_for_live(slot, generation, node_type);
        Ok(())
    }

    fn destroy_node(&mut self, id: u32) -> Result<(), UiHostError> {
        if id == ROOT_NODE_ID {
            return Err(UiHostError::CannotMutateRoot);
        }
        let target_slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.unlink_slot(target_slot);

        // O(1)-auxiliary-space post-order destruction matching `TreeUiHost`'s
        // exact post-order `free_slots` push order!
        let mut cur = target_slot;
        while self.first_child[cur] != 0 {
            cur = self.first_child[cur] as usize;
        }
        loop {
            let next_sib = self.next_sibling[cur] as usize;
            let parent = self.parents[cur] as usize;

            if self.focused_slot == cur as u32 {
                self.focused_slot = 0;
            }
            self.alive[cur] = 0;
            self.generations[cur] = (self.generations[cur].wrapping_add(1)) & GEN_MASK;
            self.parents[cur] = 0;
            self.first_child[cur] = 0;
            self.last_child[cur] = 0;
            self.prev_sibling[cur] = 0;
            self.next_sibling[cur] = 0;
            self.prop_counts[cur] = 0;
            self.overflow_props[cur].clear();
            self.text_lens[cur] = 0;
            self.free_slots.push(cur as u32);

            if cur == target_slot {
                break;
            }
            if next_sib != 0 {
                cur = next_sib;
                while self.first_child[cur] != 0 {
                    cur = self.first_child[cur] as usize;
                }
            } else {
                cur = parent;
            }
        }
        Ok(())
    }

    fn insert_before(&mut self, parent: u32, child: u32, anchor: u32) -> Result<(), UiHostError> {
        if child == ROOT_NODE_ID {
            return Err(UiHostError::CannotMutateRoot);
        }
        let parent_slot = self.resolve_slot(parent)?;
        let child_slot = self.resolve_slot(child)?;
        if parent_slot == child_slot {
            return Err(UiHostError::CycleDetected { parent, child });
        }
        let mut cursor = parent_slot;
        while cursor != 0 {
            if cursor == child_slot {
                return Err(UiHostError::CycleDetected { parent, child });
            }
            cursor = self.parents[cursor] as usize;
        }
        let anchor_slot = if anchor != 0 {
            let aslot = self.resolve_slot(anchor)?;
            if self.parents[aslot] as usize != parent_slot {
                return Err(UiHostError::InvalidAnchor { parent, anchor });
            }
            aslot
        } else {
            0
        };
        self.op_count += 1;
        if anchor_slot == child_slot && self.parents[child_slot] as usize == parent_slot {
            return Ok(());
        }

        self.unlink_slot(child_slot);
        self.parents[child_slot] = parent_slot as u32;

        if anchor_slot == 0 {
            let tail = self.last_child[parent_slot];
            self.prev_sibling[child_slot] = tail;
            self.next_sibling[child_slot] = 0;
            if tail != 0 {
                self.next_sibling[tail as usize] = child_slot as u32;
            } else {
                self.first_child[parent_slot] = child_slot as u32;
            }
            self.last_child[parent_slot] = child_slot as u32;
        } else {
            let prev = self.prev_sibling[anchor_slot];
            self.prev_sibling[child_slot] = prev;
            self.next_sibling[child_slot] = anchor_slot as u32;
            self.prev_sibling[anchor_slot] = child_slot as u32;
            if prev != 0 {
                self.next_sibling[prev as usize] = child_slot as u32;
            } else {
                self.first_child[parent_slot] = child_slot as u32;
            }
        }
        Ok(())
    }

    fn remove_child(&mut self, parent: u32, child: u32) -> Result<(), UiHostError> {
        if child == ROOT_NODE_ID {
            return Err(UiHostError::CannotMutateRoot);
        }
        let parent_slot = self.resolve_slot(parent)?;
        let child_slot = self.resolve_slot(child)?;
        if self.parents[child_slot] as usize != parent_slot {
            return Err(UiHostError::NotAChild { parent, child });
        }
        self.op_count += 1;
        self.unlink_slot(child_slot);
        Ok(())
    }

    fn set_style(&mut self, id: u32, style_id: i32) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.style_ids[slot] = if style_id < 0 { -1 } else { style_id };
        Ok(())
    }

    fn set_prop(&mut self, id: u32, prop_id: u16, value: f64) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        let count = self.prop_counts[slot] as usize;
        if count <= INLINE_PROP_CAP {
            let keys = &mut self.inline_prop_keys[slot];
            let vals = &mut self.inline_prop_vals[slot];
            match keys[..count].binary_search(&prop_id) {
                Ok(idx) => {
                    vals[idx] = value;
                }
                Err(insert_idx) => {
                    if count < INLINE_PROP_CAP {
                        keys.copy_within(insert_idx..count, insert_idx + 1);
                        vals.copy_within(insert_idx..count, insert_idx + 1);
                        keys[insert_idx] = prop_id;
                        vals[insert_idx] = value;
                        self.prop_counts[slot] = (count + 1) as u16;
                    } else {
                        // Promote inline slots into sorted overflow Vec.
                        let overflow = &mut self.overflow_props[slot];
                        overflow.clear();
                        overflow.reserve(INLINE_PROP_CAP + 1);
                        for i in 0..INLINE_PROP_CAP {
                            if i == insert_idx {
                                overflow.push((prop_id, value));
                            }
                            overflow.push((keys[i], vals[i]));
                        }
                        if insert_idx == INLINE_PROP_CAP {
                            overflow.push((prop_id, value));
                        }
                        self.prop_counts[slot] = (INLINE_PROP_CAP + 1) as u16;
                    }
                }
            }
        } else {
            let overflow = &mut self.overflow_props[slot];
            match overflow.binary_search_by_key(&prop_id, |&(k, _)| k) {
                Ok(idx) => overflow[idx].1 = value,
                Err(idx) => {
                    overflow.insert(idx, (prop_id, value));
                    self.prop_counts[slot] += 1;
                }
            }
        }
        Ok(())
    }

    fn set_text(&mut self, id: u32, text: &str) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        let bytes = text.as_bytes();
        let len = bytes.len();
        if len == 0 {
            self.text_lens[slot] = 0;
            return Ok(());
        }
        let cur_cap = self.text_caps[slot] as usize;
        if len <= cur_cap {
            let off = self.text_offsets[slot] as usize;
            self.text_arena[off..off + len].copy_from_slice(bytes);
            self.text_lens[slot] = len as u32;
        } else {
            let reserve = len.next_power_of_two().max(MIN_TEXT_SLOT_RESERVE);
            let off = self.text_arena.len();
            self.text_arena.resize(off + reserve, 0);
            self.text_arena[off..off + len].copy_from_slice(bytes);
            self.text_offsets[slot] = off as u32;
            self.text_lens[slot] = len as u32;
            self.text_caps[slot] = reserve as u32;
        }
        Ok(())
    }

    fn set_image(&mut self, id: u32, texture: i32) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.images[slot] = if texture < 0 { -1 } else { texture };
        Ok(())
    }

    fn set_mesh(&mut self, id: u32, texture: i32, data: &[u8]) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        if texture < 0 || data.is_empty() {
            self.mesh_textures[slot] = -1;
            self.mesh_lens[slot] = 0;
            self.mesh_hashes[slot] = 0;
        } else {
            let mut h = FNV_OFFSET_BASIS;
            fnv1a_bytes(&mut h, data);
            self.mesh_textures[slot] = texture;
            self.mesh_lens[slot] = data.len() as u32;
            self.mesh_hashes[slot] = h;
        }
        Ok(())
    }

    fn set_focus(&mut self, id: u32) -> Result<(), UiHostError> {
        if id == 0 {
            self.op_count += 1;
            self.focused_slot = 0;
            return Ok(());
        }
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.focused_slot = slot as u32;
        Ok(())
    }

    fn set_active(&mut self, id: u32, on: bool) -> Result<(), UiHostError> {
        let slot = self.resolve_slot(id)?;
        self.op_count += 1;
        self.active_flags[slot] = u8::from(on);
        Ok(())
    }

    fn set_debug_name(&mut self, id: u32, _name: &str) -> Result<(), UiHostError> {
        let _ = self.resolve_slot(id)?;
        Ok(())
    }

    fn set_node_bounds(&mut self, id: u32, x: i32, y: i32, w: i32, h: i32) {
        if let Ok(slot) = self.resolve_slot(id) {
            self.has_bounds[slot] = 1;
            self.bounds[slot] = [x, y, w, h];
        }
    }

    fn get_node_bounds(&self, id: u32) -> Option<(i32, i32, i32, i32)> {
        let slot = self.resolve_slot(id).ok()?;
        if self.has_bounds[slot] != 0 {
            let [x, y, w, h] = self.bounds[slot];
            return Some((x, y, w, h));
        }
        self.find_mounted_bounds_slot(ROOT_NODE_ID as usize, self.root_bounds(), slot)
    }

    fn hit_test(&self, x: i32, y: i32) -> u32 {
        self.hit_test_slot(ROOT_NODE_ID as usize, self.root_bounds(), x, y)
    }

    fn hit_test_bounds(&self, x: i32, y: i32) -> u32 {
        self.hit_test_slot(ROOT_NODE_ID as usize, self.root_bounds(), x, y)
    }

    fn load_styles(&mut self, dcst_bytes: &[u8]) -> Result<(), UiHostError> {
        if dcst_bytes.len() < 4 || &dcst_bytes[..4] != b"DCST" {
            return Err(UiHostError::InvalidStyleTable);
        }
        self.op_count += 1;
        self.styles_table.clear();
        self.styles_table.extend_from_slice(dcst_bytes);
        self.has_styles_table = true;
        Ok(())
    }

    fn intern_style_class(&mut self, class_str: &str) -> i32 {
        let Some(canonical) = canonicalize_style_classes(class_str) else {
            return -1;
        };
        if let Some(&id) = self.interned_styles.get(&canonical) {
            return id;
        }
        let id = self.next_style_id;
        self.next_style_id += 1;
        self.interned_styles.insert(canonical, id);
        id
    }

    fn set_viewport(&mut self, w: i32, h: i32) {
        self.viewport = (w, h);
    }

    fn scene_checksum(&self) -> u64 {
        // O(1)-space parent-pointer Euler tour over the mounted scene tree
        // rooted at slot 1: zero recursion and zero heap allocations!
        let mut hash = FNV_OFFSET_BASIS;
        let root = ROOT_NODE_ID as usize;
        let mut cur = root;
        let mut descending = true;
        loop {
            if descending {
                self.hash_node_enter(cur, &mut hash);
                let first = self.first_child[cur] as usize;
                if first != 0 {
                    cur = first;
                    continue;
                }
                descending = false;
            } else {
                fnv1a_byte(&mut hash, 0xFF);
                if cur == root {
                    break;
                }
                let next = self.next_sibling[cur] as usize;
                if next != 0 {
                    cur = next;
                    descending = true;
                } else {
                    cur = self.parents[cur] as usize;
                }
            }
        }
        hash
    }

    fn host_op_count(&self) -> u64 {
        self.op_count
    }

    fn reset_host_op_count(&mut self) {
        self.op_count = 0;
    }

    fn reset_scene(&mut self) {
        self.alive.truncate(2);
        self.generations.truncate(2);
        self.node_types.truncate(2);
        self.parents.truncate(2);
        self.first_child.truncate(2);
        self.last_child.truncate(2);
        self.prev_sibling.truncate(2);
        self.next_sibling.truncate(2);
        self.style_ids.truncate(2);
        self.images.truncate(2);
        self.mesh_textures.truncate(2);
        self.mesh_lens.truncate(2);
        self.mesh_hashes.truncate(2);
        self.active_flags.truncate(2);
        self.has_bounds.truncate(2);
        self.bounds.truncate(2);
        self.prop_counts.truncate(2);
        self.inline_prop_keys.truncate(2);
        self.inline_prop_vals.truncate(2);
        self.overflow_props.truncate(2);
        self.text_arena.clear();
        self.text_offsets.truncate(2);
        self.text_lens.truncate(2);
        self.text_caps.truncate(2);
        self.free_slots.clear();
        self.reset_slot_for_live(1, 0, NODE_VIEW);
        self.focused_slot = 0;
        self.op_count = 0;
    }
}

// ---------------------------------------------------------------------------
// Input, Ports, and Delivery Types
// ---------------------------------------------------------------------------

/// Phase of a touch contact in PocketJS's 32-bit packed contact word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TouchPhase {
    Down = 0,
    Move = 1,
    Up = 2,
}

/// Decoded touch contact matching PocketJS's 32-bit contact packing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchContact {
    pub x: u16,
    pub y: u16,
    pub contact_id: u8,
    pub phase: TouchPhase,
    pub cancelled: bool,
}

impl TouchContact {
    #[inline]
    pub const fn down(contact_id: u8, x: u16, y: u16) -> Self {
        Self {
            x,
            y,
            contact_id,
            phase: TouchPhase::Down,
            cancelled: false,
        }
    }

    #[inline]
    pub const fn mv(contact_id: u8, x: u16, y: u16) -> Self {
        Self {
            x,
            y,
            contact_id,
            phase: TouchPhase::Move,
            cancelled: false,
        }
    }

    #[inline]
    pub const fn up(contact_id: u8, x: u16, y: u16) -> Self {
        Self {
            x,
            y,
            contact_id,
            phase: TouchPhase::Up,
            cancelled: false,
        }
    }

    /// Packs this contact into a 32-bit word (bit 30 marks cancellation).
    #[inline]
    pub const fn pack(self) -> u32 {
        let x = (self.x as u32) & 0x0FFF;
        let y = ((self.y as u32) & 0x0FFF) << 12;
        let id = ((self.contact_id as u32) & 0x0F) << 24;
        let phase = ((self.phase as u32) & 0x03) << 28;
        let cancel = if self.cancelled { TOUCH_CANCEL_BIT } else { 0 };
        x | y | id | phase | cancel
    }

    /// Unpacks a 32-bit contact word produced by [`TouchContact::pack`].
    #[inline]
    pub const fn unpack(word: u32) -> Self {
        let x = (word & 0x0FFF) as u16;
        let y = ((word >> 12) & 0x0FFF) as u16;
        let contact_id = ((word >> 24) & 0x0F) as u8;
        let phase = match (word >> 28) & 0x03 {
            0 => TouchPhase::Down,
            1 => TouchPhase::Move,
            _ => TouchPhase::Up,
        };
        let cancelled = (word & TOUCH_CANCEL_BIT) != 0;
        Self {
            x,
            y,
            contact_id,
            phase,
            cancelled,
        }
    }
}

/// Input supplied to [`LinearAppDriver::tick`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickInput {
    /// Monotonic tick number counted from `0`.
    pub tick: u64,
    /// Physical button bitmask.
    pub buttons: u32,
    /// Packed 32-bit touch contact words (`null` in JS when empty).
    pub touches: Vec<u32>,
    /// Node handles hit by each contact at the down edge (`null` in JS when `touches` is empty).
    pub hits: Vec<i32>,
}

impl TickInput {
    /// An idle tick with no buttons pressed and no active touch contacts.
    #[inline]
    pub const fn idle(tick: u64) -> Self {
        Self {
            tick,
            buttons: 0,
            touches: Vec::new(),
            hits: Vec::new(),
        }
    }

    /// A tick with a button bitmask and no touch contacts.
    #[inline]
    pub const fn buttons(tick: u64, buttons: u32) -> Self {
        Self {
            tick,
            buttons,
            touches: Vec::new(),
            hits: Vec::new(),
        }
    }

    /// A tick carrying packed touch contact words and their resolved hit node IDs.
    #[inline]
    pub fn with_touches(tick: u64, buttons: u32, touches: Vec<u32>, hits: Vec<i32>) -> Self {
        Self {
            tick,
            buttons,
            touches,
            hits,
        }
    }

    /// True if any button bit is non-zero or at least one touch contact is present.
    #[inline]
    pub fn has_activity(&self) -> bool {
        self.buttons != 0 || !self.touches.is_empty()
    }
}

/// Outcome of a single [`LinearAppDriver::tick`] frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TickOutcome {
    pub tick: u64,
    /// True when the driver skipped entering JavaScript altogether.
    pub skipped_idle: bool,
    /// Flags bitmask returned by `app.pre`.
    pub flags: u32,
    /// True if `app.step(root)` was invoked.
    pub did_step: bool,
    /// True if `app.view(root)` was invoked.
    pub did_view: bool,
    /// True if `app.checkpoint(root)` was invoked.
    pub did_checkpoint: bool,
    /// Number of native port completions delivered via `app.deliver` in Step 1.
    pub deliveries_processed: u32,
    /// True if `app.step` threw and the driver recovered via `app.recover` / atomic backup.
    pub recovered_from_error: bool,
    /// Error message captured if `app.step` threw.
    pub step_error: Option<String>,
    /// Error message captured if `app.view` threw (root remained intact).
    pub view_error: Option<String>,
    /// Next wake-up tick returned by `app.post` (`-1` when input-only).
    pub next_wake: i64,
    /// Number of microtask promise jobs drained in Step 7.
    pub jobs_executed: u32,
}

/// How [`LinearAppDriver::mount_with_reload`] or [`LinearAppDriver::mount_from_replacement_snapshot`]
/// hydrated the initial model (`Design D22`, `Implementation §13`, `Quality & Tooling §3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadDisposition {
    /// No previous state was supplied (`init()` called).
    FreshInit,
    /// Structure hash matched (`decode(previous_encoded)` called).
    DecodedSameSchema,
    /// Structure hash changed and `app.migrate(previous_schema, previous_encoded)` succeeded.
    MigratedFromOldSchema,
    /// Structure hash changed without `app.migrate` (`init()` called with a notice).
    FallbackInitNoMigrate,
}

/// Host-held state snapshot captured at a frame boundary before replacing a running application
/// underneath its live state (`Design D22`, `Implementation §13`).
///
/// Carries the model's structure hash (`schema`), its encoded text, and any registered numeric
/// workspaces (`buffer(...)`). Local transient state, pending timers, and unfinished async work
/// belong to the dropped runtime and are intentionally excluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppReplacementSnapshot {
    pub schema: String,
    pub encoded_model: String,
    pub workspaces_json: Option<String>,
}

/// Value payload delivered to `app.deliver(request, ok, value)` between ticks
/// and recorded in deterministic [`Tape`]s.
#[derive(Clone, Debug, PartialEq)]
pub enum DeliveryValue {
    Undefined,
    Null,
    Bool(bool),
    Int(i32),
    Float(f64),
    String(String),
    /// Materializes as a `Uint8Array` in JavaScript.
    Bytes(Vec<u8>),
}

/// Builder for a native port implementation installed at `ui.__pui_ports[name]`.
#[derive(Clone, Default)]
pub struct NativePort {
    methods: Vec<(String, u32, Rc<HostFn>)>,
}

impl fmt::Debug for NativePort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.methods.iter().map(|(n, _, _)| n.as_str()).collect();
        f.debug_struct("NativePort")
            .field("methods", &names)
            .finish()
    }
}

impl NativePort {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a host function member `name` with `length` to this port.
    pub fn add_fn(
        &mut self,
        name: &str,
        length: u32,
        body: impl Fn(&mut NativeCx<'_>, NativeCall) -> Result<Value, Throw> + 'static,
    ) -> &mut Self {
        self.methods
            .push((String::from(name), length, Rc::new(body)));
        self
    }

    /// Builder-style variant of [`NativePort::add_fn`].
    pub fn with_fn(
        mut self,
        name: &str,
        length: u32,
        body: impl Fn(&mut NativeCx<'_>, NativeCall) -> Result<Value, Throw> + 'static,
    ) -> Self {
        self.add_fn(name, length, body);
        self
    }
}

// ---------------------------------------------------------------------------
// Tape Recorder & Deterministic Replayer
// ---------------------------------------------------------------------------

/// One asynchronous port delivery recorded prior to a [`TapeFrame`].
#[derive(Clone, Debug, PartialEq)]
pub struct TapeDelivery {
    pub request_id: u32,
    pub ok: bool,
    pub value: DeliveryValue,
}

/// One frame recorded in a [`Tape`].
#[derive(Clone, Debug, PartialEq)]
pub struct TapeFrame {
    pub tick: u64,
    pub buttons: u32,
    pub touches: Vec<u32>,
    pub hits: Vec<i32>,
    pub deliveries: Vec<TapeDelivery>,
    pub expected_checksum: u64,
}

/// Deterministic input, port-delivery, and scene-checksum tape for
/// `qjsc ui test` and `qjsc ui replay`.
#[derive(Clone, Debug, PartialEq)]
pub struct Tape {
    pub viewport: (i32, i32),
    pub tick_hz: u32,
    pub schema: String,
    pub initial_checksum: Option<u64>,
    pub frames: Vec<TapeFrame>,
}

/// Error decoding a [`Tape`] from text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TapeError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for TapeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "tape parse error at line {}: {}",
            self.line, self.message
        )
    }
}

impl core::error::Error for TapeError {}

impl Tape {
    pub fn new(viewport: (i32, i32), tick_hz: u32, schema: impl Into<String>) -> Self {
        Self {
            viewport,
            tick_hz,
            schema: schema.into(),
            initial_checksum: None,
            frames: Vec::new(),
        }
    }

    /// Serializes this tape into a compact, deterministic, line-oriented ASCII
    /// format without requiring `serde`.
    pub fn encode(&self) -> String {
        use core::fmt::Write;
        let mut out = String::new();
        out.push_str("PUI_TAPE v1\n");
        let _ = writeln!(out, "viewport {} {}", self.viewport.0, self.viewport.1);
        let _ = writeln!(out, "tick_hz {}", self.tick_hz);
        out.push_str("schema ");
        encode_quoted_str(&self.schema, &mut out);
        out.push('\n');
        if let Some(init_cs) = self.initial_checksum {
            let _ = writeln!(out, "mount_checksum 0x{init_cs:016x}");
        }
        for frame in &self.frames {
            for del in &frame.deliveries {
                let ok_flag = u8::from(del.ok);
                let _ = write!(out, "deliver {} {} ", del.request_id, ok_flag);
                encode_delivery_value(&del.value, &mut out);
                out.push('\n');
            }
            let _ = write!(out, "frame {} 0x{:x} [", frame.tick, frame.buttons);
            for (i, &t) in frame.touches.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let _ = write!(out, "0x{t:x}");
            }
            out.push_str("] [");
            for (i, &h) in frame.hits.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{h}");
            }
            let _ = writeln!(out, "] 0x{:016x}", frame.expected_checksum);
        }
        out
    }

    /// Deserializes a [`Tape`] produced by [`Tape::encode`].
    pub fn decode(text: &str) -> Result<Self, TapeError> {
        let mut lines = text.lines().enumerate();
        let mut saw_header = false;
        let mut viewport = (DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H);
        let mut tick_hz = DEFAULT_TICK_HZ;
        let mut schema = String::new();
        let mut initial_checksum = None;
        let mut frames = Vec::new();
        let mut pending_deliveries: Vec<TapeDelivery> = Vec::new();

        for (idx, raw_line) in &mut lines {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if !saw_header {
                if trimmed != "PUI_TAPE v1" {
                    return Err(TapeError {
                        line: line_no,
                        message: String::from("expected 'PUI_TAPE v1' header"),
                    });
                }
                saw_header = true;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("viewport ") {
                let mut parts = rest.split_ascii_whitespace();
                let w = parse_i32_tok(parts.next(), line_no, "viewport width")?;
                let h = parse_i32_tok(parts.next(), line_no, "viewport height")?;
                if parts.next().is_some() {
                    return Err(TapeError {
                        line: line_no,
                        message: String::from("unexpected trailing tokens in viewport"),
                    });
                }
                viewport = (w, h);
            } else if let Some(rest) = trimmed.strip_prefix("tick_hz ") {
                tick_hz = parse_u32_tok(Some(rest.trim()), line_no, "tick_hz")?;
            } else if let Some(rest) = trimmed.strip_prefix("schema ") {
                schema = decode_quoted_str(rest.trim(), line_no)?;
            } else if let Some(rest) = trimmed.strip_prefix("mount_checksum ") {
                initial_checksum = Some(parse_u64_hex_or_dec(
                    rest.trim(),
                    line_no,
                    "mount_checksum",
                )?);
            } else if let Some(rest) = trimmed.strip_prefix("deliver ") {
                let (req_tok, rem1) = split_first_ws(rest.trim(), line_no, "deliver request_id")?;
                let (ok_tok, val_tok) = split_first_ws(rem1, line_no, "deliver ok flag")?;
                let request_id = parse_u32_tok(Some(req_tok), line_no, "request_id")?;
                let ok = match ok_tok {
                    "1" | "true" => true,
                    "0" | "false" => false,
                    _ => {
                        return Err(TapeError {
                            line: line_no,
                            message: format!("invalid deliver ok flag '{ok_tok}'"),
                        });
                    }
                };
                let value = decode_delivery_value(val_tok.trim(), line_no)?;
                pending_deliveries.push(TapeDelivery {
                    request_id,
                    ok,
                    value,
                });
            } else if let Some(rest) = trimmed.strip_prefix("frame ") {
                let (tick_tok, rem1) = split_first_ws(rest.trim(), line_no, "frame tick")?;
                let (btn_tok, rem2) = split_first_ws(rem1, line_no, "frame buttons")?;
                let tick = parse_u64_hex_or_dec(tick_tok, line_no, "tick")?;
                let buttons = parse_u32_hex_or_dec(btn_tok, line_no, "buttons")?;
                let (touches_raw, rem3) = extract_bracketed(rem2, line_no, "touches")?;
                let (hits_raw, rem4) = extract_bracketed(rem3, line_no, "hits")?;
                let expected_checksum =
                    parse_u64_hex_or_dec(rem4.trim(), line_no, "expected_checksum")?;

                let mut touches = Vec::new();
                if !touches_raw.trim().is_empty() {
                    for item in touches_raw.split(',') {
                        touches.push(parse_u32_hex_or_dec(item.trim(), line_no, "touch word")?);
                    }
                }
                let mut hits = Vec::new();
                if !hits_raw.trim().is_empty() {
                    for item in hits_raw.split(',') {
                        hits.push(parse_i32_tok(Some(item.trim()), line_no, "hit id")?);
                    }
                }
                frames.push(TapeFrame {
                    tick,
                    buttons,
                    touches,
                    hits,
                    deliveries: core::mem::take(&mut pending_deliveries),
                    expected_checksum,
                });
            } else {
                return Err(TapeError {
                    line: line_no,
                    message: format!("unrecognized tape directive '{trimmed}'"),
                });
            }
        }

        if !saw_header {
            return Err(TapeError {
                line: 1,
                message: String::from("empty tape (missing 'PUI_TAPE v1' header)"),
            });
        }
        if !pending_deliveries.is_empty() {
            return Err(TapeError {
                line: text.lines().count().max(1),
                message: String::from("trailing 'deliver' entry without a following 'frame'"),
            });
        }

        Ok(Self {
            viewport,
            tick_hz,
            schema,
            initial_checksum,
            frames,
        })
    }
}

fn encode_quoted_str(s: &str, out: &mut String) {
    use core::fmt::Write;
    out.push('"');
    for b in s.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7E => out.push(b as char),
            other => {
                let _ = write!(out, "\\x{other:02x}");
            }
        }
    }
    out.push('"');
}

fn decode_quoted_str(s: &str, line: usize) -> Result<String, TapeError> {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return Err(TapeError {
            line,
            message: String::from("expected double-quoted string"),
        });
    }
    let inner = &bytes[1..bytes.len() - 1];
    let mut raw = Vec::with_capacity(inner.len());
    let mut i = 0usize;
    while i < inner.len() {
        if inner[i] == b'\\' {
            i += 1;
            if i >= inner.len() {
                return Err(TapeError {
                    line,
                    message: String::from("unterminated escape in quoted string"),
                });
            }
            match inner[i] {
                b'"' => raw.push(b'"'),
                b'\\' => raw.push(b'\\'),
                b'n' => raw.push(b'\n'),
                b'r' => raw.push(b'\r'),
                b't' => raw.push(b'\t'),
                b'x' => {
                    if i + 2 >= inner.len() {
                        return Err(TapeError {
                            line,
                            message: String::from("truncated \\xHH escape"),
                        });
                    }
                    let hi = hex_nibble(inner[i + 1], line)?;
                    let lo = hex_nibble(inner[i + 2], line)?;
                    raw.push((hi << 4) | lo);
                    i += 2;
                }
                other => {
                    return Err(TapeError {
                        line,
                        message: format!("unknown string escape '\\{}'", other as char),
                    });
                }
            }
            i += 1;
        } else {
            raw.push(inner[i]);
            i += 1;
        }
    }
    String::from_utf8(raw).map_err(|_| TapeError {
        line,
        message: String::from("decoded string is not valid UTF-8"),
    })
}

fn hex_nibble(b: u8, line: usize) -> Result<u8, TapeError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(TapeError {
            line,
            message: format!("invalid hex digit '{}'", b as char),
        }),
    }
}

fn encode_delivery_value(value: &DeliveryValue, out: &mut String) {
    use core::fmt::Write;
    match value {
        DeliveryValue::Undefined => out.push_str("undef"),
        DeliveryValue::Null => out.push_str("null"),
        DeliveryValue::Bool(b) => out.push_str(if *b { "bool:1" } else { "bool:0" }),
        DeliveryValue::Int(v) => {
            let _ = write!(out, "int:{v}");
        }
        DeliveryValue::Float(v) => {
            let _ = write!(out, "f64:0x{:016x}", v.to_bits());
        }
        DeliveryValue::String(s) => {
            out.push_str("str:");
            encode_quoted_str(s, out);
        }
        DeliveryValue::Bytes(bytes) => {
            out.push_str("bytes:");
            for &b in bytes {
                let _ = write!(out, "{b:02x}");
            }
        }
    }
}

fn decode_delivery_value(tok: &str, line: usize) -> Result<DeliveryValue, TapeError> {
    if tok == "undef" {
        return Ok(DeliveryValue::Undefined);
    }
    if tok == "null" {
        return Ok(DeliveryValue::Null);
    }
    if let Some(rest) = tok.strip_prefix("bool:") {
        return match rest {
            "1" | "true" => Ok(DeliveryValue::Bool(true)),
            "0" | "false" => Ok(DeliveryValue::Bool(false)),
            _ => Err(TapeError {
                line,
                message: format!("invalid bool payload '{rest}'"),
            }),
        };
    }
    if let Some(rest) = tok.strip_prefix("int:") {
        return Ok(DeliveryValue::Int(parse_i32_tok(
            Some(rest),
            line,
            "int delivery",
        )?));
    }
    if let Some(rest) = tok.strip_prefix("f64:") {
        let bits = parse_u64_hex_or_dec(rest, line, "f64 bits")?;
        return Ok(DeliveryValue::Float(f64::from_bits(bits)));
    }
    if let Some(rest) = tok.strip_prefix("str:") {
        return Ok(DeliveryValue::String(decode_quoted_str(rest, line)?));
    }
    if let Some(rest) = tok.strip_prefix("bytes:") {
        let raw = rest.as_bytes();
        if !raw.len().is_multiple_of(2) {
            return Err(TapeError {
                line,
                message: String::from("odd-length hex string in bytes delivery"),
            });
        }
        let mut out = Vec::with_capacity(raw.len() / 2);
        let mut i = 0usize;
        while i < raw.len() {
            let hi = hex_nibble(raw[i], line)?;
            let lo = hex_nibble(raw[i + 1], line)?;
            out.push((hi << 4) | lo);
            i += 2;
        }
        return Ok(DeliveryValue::Bytes(out));
    }
    Err(TapeError {
        line,
        message: format!("unrecognized delivery value '{tok}'"),
    })
}

fn split_first_ws<'a>(
    s: &'a str,
    line: usize,
    label: &str,
) -> Result<(&'a str, &'a str), TapeError> {
    let s = s.trim_start();
    let Some(pos) = s.find(|c: char| c.is_ascii_whitespace()) else {
        return Err(TapeError {
            line,
            message: format!("missing fields after {label}"),
        });
    };
    Ok((&s[..pos], s[pos..].trim_start()))
}

fn extract_bracketed<'a>(
    s: &'a str,
    line: usize,
    label: &str,
) -> Result<(&'a str, &'a str), TapeError> {
    let s = s.trim_start();
    if !s.starts_with('[') {
        return Err(TapeError {
            line,
            message: format!("expected '[' for {label}"),
        });
    }
    let Some(end) = s.find(']') else {
        return Err(TapeError {
            line,
            message: format!("unterminated '[' for {label}"),
        });
    };
    Ok((&s[1..end], &s[end + 1..]))
}

fn parse_i32_tok(tok: Option<&str>, line: usize, label: &str) -> Result<i32, TapeError> {
    let s = tok.ok_or_else(|| TapeError {
        line,
        message: format!("missing {label}"),
    })?;
    s.parse::<i32>().map_err(|_| TapeError {
        line,
        message: format!("invalid {label} '{s}'"),
    })
}

fn parse_u32_tok(tok: Option<&str>, line: usize, label: &str) -> Result<u32, TapeError> {
    let s = tok.ok_or_else(|| TapeError {
        line,
        message: format!("missing {label}"),
    })?;
    s.parse::<u32>().map_err(|_| TapeError {
        line,
        message: format!("invalid {label} '{s}'"),
    })
}

fn parse_u32_hex_or_dec(s: &str, line: usize, label: &str) -> Result<u32, TapeError> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        s.parse::<u32>()
    }
    .map_err(|_| TapeError {
        line,
        message: format!("invalid {label} '{s}'"),
    })
}

fn parse_u64_hex_or_dec(s: &str, line: usize, label: &str) -> Result<u64, TapeError> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
    } else {
        s.parse::<u64>()
    }
    .map_err(|_| TapeError {
        line,
        message: format!("invalid {label} '{s}'"),
    })
}

// ---------------------------------------------------------------------------
// LinearAppDriver<B: UiBackend>
// ---------------------------------------------------------------------------

const MAX_CACHED_TOUCH_ARITY: usize = 10;

/// Errors returned by [`LinearAppDriver`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverError {
    /// Out-of-memory or arena limit hit on the QuickJS-Oxide heap.
    Heap(HeapError),
    /// Backend scene error.
    Host(UiHostError),
    /// [`LinearAppDriver::install`] was already called on this driver.
    AlreadyInstalled,
    /// [`LinearAppDriver::install`] must be called before mounting or registering runtime values.
    NotInstalled,
    /// Application script never called `ui.__pui_mount(app)`.
    NotRegistered,
    /// Application script called `ui.__pui_mount(app)` more than once.
    MultipleRegistrations(u32),
    /// [`LinearAppDriver::mount`] was already called.
    AlreadyMounted,
    /// Operation requires a mounted application.
    NotMounted,
    /// `app.version` was missing or not `1`.
    UnsupportedVersion(i32),
    /// Required member on `app` was missing or not callable.
    MissingMethod(&'static str),
    /// Optional member on `app` was defined (not `undefined`) with a non-callable value.
    InvalidMethod(&'static str),
    /// `app.step` threw an exception and `app.recover` was not provided.
    StepFailedWithoutRecover(String),
    /// Uncaught JavaScript exception in a protocol phase.
    JsException {
        phase: &'static str,
        message: String,
    },
    /// Scene checksum during tape replay differed from the recorded expectation.
    ChecksumMismatch {
        frame_index: Option<usize>,
        tick: u64,
        expected: u64,
        actual: u64,
    },
}

impl From<HeapError> for DriverError {
    fn from(err: HeapError) -> Self {
        Self::Heap(err)
    }
}

impl From<UiHostError> for DriverError {
    fn from(err: UiHostError) -> Self {
        Self::Host(err)
    }
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Heap(err) => write!(f, "heap error: {err}"),
            Self::Host(err) => write!(f, "ui host error: {err}"),
            Self::AlreadyInstalled => write!(f, "globalThis.ui is already installed"),
            Self::NotInstalled => write!(f, "globalThis.ui has not been installed yet"),
            Self::NotRegistered => write!(f, "application did not call ui.__pui_mount(app)"),
            Self::MultipleRegistrations(n) => {
                write!(
                    f,
                    "application called ui.__pui_mount(app) {n} times (expected once)"
                )
            }
            Self::AlreadyMounted => write!(f, "application is already mounted"),
            Self::NotMounted => write!(f, "application is not mounted"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported linear protocol version {v} (expected 1)")
            }
            Self::MissingMethod(name) => {
                write!(f, "registered app is missing required callable '{name}'")
            }
            Self::InvalidMethod(name) => {
                write!(f, "registered app member '{name}' is not callable")
            }
            Self::StepFailedWithoutRecover(msg) => {
                write!(f, "app.step threw without app.recover handler: {msg}")
            }
            Self::JsException { phase, message } => {
                write!(f, "JavaScript exception during '{phase}': {message}")
            }
            Self::ChecksumMismatch {
                frame_index,
                tick,
                expected,
                actual,
            } => match frame_index {
                Some(idx) => write!(
                    f,
                    "tape replay checksum mismatch at frame {idx} (tick {tick}): expected 0x{expected:016x}, got 0x{actual:016x}"
                ),
                None => write!(
                    f,
                    "tape replay mount checksum mismatch: expected 0x{expected:016x}, got 0x{actual:016x}"
                ),
            },
        }
    }
}

impl core::error::Error for DriverError {}

struct SharedDriverState<B> {
    backend: B,
    mount_count: u32,
    app_handle: Option<Handle>,
    cmd_scratch: Vec<i32>,
    flush_calls: u64,
}

#[derive(Clone, Copy)]
struct CachedTouchArrays {
    touches_view: Handle,
    touches_buf: ObjectId,
    hits_view: Handle,
    hits_buf: ObjectId,
}

#[derive(Clone, Debug)]
struct PendingDelivery {
    request_id: u32,
    ok: bool,
    value: DeliveryValue,
}

/// Protocol v1 host driver binding a [`UiBackend`] to an [`oxide_core::Runtime`](Runtime).
pub struct LinearAppDriver<B: UiBackend> {
    shared: Rc<RefCell<SharedDriverState<B>>>,
    viewport: (i32, i32),
    tick_hz: u32,
    dev_atomic_mode: bool,
    dev_atomic_override: Option<bool>,
    installed: bool,
    mounted: bool,
    schema: String,
    next_wake: i64,
    last_buttons: u32,
    active_contact_hits: [i32; 16],

    // Handles held on `Runtime` once installed / mounted.
    ui_handle: Option<Handle>,
    ports_handle: Option<Handle>,
    fn_init: Option<Handle>,
    fn_pre: Option<Handle>,
    fn_step: Option<Handle>,
    fn_view: Option<Handle>,
    fn_checkpoint: Option<Handle>,
    fn_post: Option<Handle>,
    fn_recover: Option<Handle>,
    fn_deliver: Option<Handle>,
    fn_encode: Option<Handle>,
    fn_decode: Option<Handle>,
    fn_migrate: Option<Handle>,
    fn_snapshot_workspaces: Option<Handle>,
    fn_restore_workspaces: Option<Handle>,
    fn_devtools: Option<Handle>,
    fn_q_len: Option<Handle>,
    fn_on_view_err: Option<Handle>,
    active_view_error_node: Option<u32>,
    touch_cache: [Option<CachedTouchArrays>; MAX_CACHED_TOUCH_ARITY],

    // Pre-install native ports and inter-tick port completions.
    queued_ports: Vec<(String, NativePort)>,
    pending_deliveries: VecDeque<PendingDelivery>,

    // Optional deterministic tape recording.
    recording: bool,
    tape: Option<Tape>,
}

impl<B: UiBackend + 'static> LinearAppDriver<B> {
    /// Creates a new driver with default 466x466 viewport and 60 Hz tick rate.
    pub fn new(backend: B) -> Self {
        Self::with_config(
            backend,
            (DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H),
            DEFAULT_TICK_HZ,
        )
    }

    /// Creates a new driver with custom viewport `(w, h)` and `tick_hz`.
    pub fn with_config(mut backend: B, viewport: (i32, i32), tick_hz: u32) -> Self {
        backend.set_viewport(viewport.0, viewport.1);
        Self {
            shared: Rc::new(RefCell::new(SharedDriverState {
                backend,
                mount_count: 0,
                app_handle: None,
                cmd_scratch: Vec::with_capacity(256),
                flush_calls: 0,
            })),
            viewport,
            tick_hz: tick_hz.max(1),
            dev_atomic_mode: false,
            dev_atomic_override: None,
            installed: false,
            mounted: false,
            schema: String::new(),
            next_wake: -1,
            last_buttons: 0,
            active_contact_hits: [0; 16],
            ui_handle: None,
            ports_handle: None,
            fn_init: None,
            fn_pre: None,
            fn_step: None,
            fn_view: None,
            fn_checkpoint: None,
            fn_post: None,
            fn_recover: None,
            fn_deliver: None,
            fn_encode: None,
            fn_decode: None,
            fn_migrate: None,
            fn_snapshot_workspaces: None,
            fn_restore_workspaces: None,
            fn_devtools: None,
            fn_q_len: None,
            fn_on_view_err: None,
            active_view_error_node: None,
            touch_cache: [None; MAX_CACHED_TOUCH_ARITY],
            queued_ports: Vec::new(),
            pending_deliveries: VecDeque::new(),
            recording: false,
            tape: None,
        }
    }

    #[inline]
    pub fn viewport(&self) -> (i32, i32) {
        self.viewport
    }

    #[inline]
    pub fn tick_hz(&self) -> u32 {
        self.tick_hz
    }

    /// Enables or disables development atomic step backup (cloning/encoding the
    /// linear root before `app.step` so a throwing step loses zero state).
    #[inline]
    pub fn set_dev_atomic_mode(&mut self, enabled: bool) {
        self.dev_atomic_mode = enabled;
        self.dev_atomic_override = Some(enabled);
    }

    #[inline]
    pub fn dev_atomic_mode(&self) -> bool {
        self.dev_atomic_mode
    }

    /// Model structure hash reported by `app.schema` at mount time.
    #[inline]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Next scheduled wake-up tick returned by the latest `app.post()` (`-1` if none).
    #[inline]
    pub fn next_wake(&self) -> i64 {
        self.next_wake
    }

    /// True after [`LinearAppDriver::mount`] has succeeded.
    #[inline]
    pub fn is_mounted(&self) -> bool {
        self.mounted
    }

    /// True if JS code has called `ui.__pui_mount(app)`.
    #[inline]
    pub fn is_app_registered(&self) -> bool {
        self.shared.borrow().app_handle.is_some()
    }

    /// Borrows the underlying [`UiBackend`].
    #[inline]
    pub fn backend(&self) -> core::cell::Ref<'_, B> {
        core::cell::Ref::map(self.shared.borrow(), |s| &s.backend)
    }

    /// Mutably borrows the underlying [`UiBackend`].
    #[inline]
    pub fn backend_mut(&mut self) -> core::cell::RefMut<'_, B> {
        core::cell::RefMut::map(self.shared.borrow_mut(), |s| &mut s.backend)
    }

    /// Convenience wrapper returning `backend.scene_checksum()`.
    #[inline]
    pub fn scene_checksum(&self) -> u64 {
        self.shared.borrow().backend.scene_checksum()
    }

    /// Convenience wrapper returning `backend.host_op_count()`.
    #[inline]
    pub fn host_op_count(&self) -> u64 {
        self.shared.borrow().backend.host_op_count()
    }

    /// Convenience wrapper resetting `backend.host_op_count()` to `0`.
    #[inline]
    pub fn reset_host_op_count(&mut self) {
        self.shared.borrow_mut().backend.reset_host_op_count();
    }

    /// Number of `ui.flushCommands` calls executed by JavaScript.
    #[inline]
    pub fn flush_call_count(&self) -> u64 {
        self.shared.borrow().flush_calls
    }

    /// Enables deterministic [`Tape`] recording for subsequent `mount` and `tick` calls.
    pub fn start_recording(&mut self) {
        self.recording = true;
        let mut tape = Tape::new(self.viewport, self.tick_hz, self.schema.clone());
        if self.mounted {
            tape.initial_checksum = Some(self.scene_checksum());
        }
        self.tape = Some(tape);
    }

    /// Stops recording and returns a reference to the recorded [`Tape`], if any.
    pub fn stop_recording(&mut self) -> Option<&Tape> {
        self.recording = false;
        self.tape.as_ref()
    }

    /// Borrows the currently recorded [`Tape`], if recording was started.
    #[inline]
    pub fn recorded_tape(&self) -> Option<&Tape> {
        self.tape.as_ref()
    }

    /// Takes ownership of the recorded [`Tape`] and stops recording.
    pub fn take_tape(&mut self) -> Option<Tape> {
        self.recording = false;
        self.tape.take()
    }

    /// Registers a [`NativePort`] under `ui.__pui_ports[name]`. May be called
    /// either before [`LinearAppDriver::install`] or after `install` (prior to
    /// evaluating the application script).
    pub fn register_port(
        &mut self,
        runtime: &mut Runtime,
        name: &str,
        port: NativePort,
    ) -> Result<(), DriverError> {
        if !self.installed {
            self.queued_ports.push((String::from(name), port));
            return Ok(());
        }
        self.install_native_port_now(runtime, name, &port)
    }

    /// Installs an arbitrary JavaScript value (object or host object) at
    /// `ui.__pui_ports[name]`. Requires [`LinearAppDriver::install`] first.
    pub fn register_port_value(
        &mut self,
        runtime: &mut Runtime,
        name: &str,
        implementation: Value,
    ) -> Result<(), DriverError> {
        let ports_handle = self.ports_handle.ok_or(DriverError::NotInstalled)?;
        let ports_obj = runtime
            .held(ports_handle)
            .as_object()
            .expect("ui.__pui_ports is an object");
        runtime
            .set_str(ports_obj, name, implementation)
            .map_err(|t| throw_to_driver_error(runtime, "register_port", t))?;
        Ok(())
    }

    /// Queues a completed native port request to be delivered via
    /// `app.deliver(request_id, ok, value)` in Step 1 of the next tick.
    pub fn queue_delivery(&mut self, request_id: u32, ok: bool, value: DeliveryValue) {
        self.pending_deliveries.push_back(PendingDelivery {
            request_id,
            ok,
            value,
        });
    }

    /// Number of queued native port deliveries waiting for the next tick.
    #[inline]
    pub fn pending_delivery_count(&self) -> usize {
        self.pending_deliveries.len()
    }

    /// Builds a [`TickInput`] from high-level [`TouchContact`]s, resolving
    /// `backend.hit_test(x, y)` at each contact's `Down` edge and retaining
    /// that target node handle across `Move` and `Up` edges.
    pub fn make_touch_input(
        &mut self,
        tick: u64,
        buttons: u32,
        contacts: &[TouchContact],
    ) -> TickInput {
        let mut touches = Vec::with_capacity(contacts.len());
        let mut hits = Vec::with_capacity(contacts.len());
        for c in contacts {
            let cid = (c.contact_id & 0x0F) as usize;
            let hit = match c.phase {
                TouchPhase::Down => {
                    let h = self
                        .shared
                        .borrow()
                        .backend
                        .hit_test(i32::from(c.x), i32::from(c.y))
                        as i32;
                    self.active_contact_hits[cid] = h;
                    h
                }
                TouchPhase::Move => self.active_contact_hits[cid],
                TouchPhase::Up => {
                    let h = self.active_contact_hits[cid];
                    self.active_contact_hits[cid] = 0;
                    h
                }
            };
            if c.cancelled {
                self.active_contact_hits[cid] = 0;
            }
            touches.push(c.pack());
            hits.push(hit);
        }
        TickInput {
            tick,
            buttons,
            touches,
            hits,
        }
    }

    /// Installs `globalThis.ui` with all Protocol v1 operations, metadata,
    /// `ui.__pui_ports`, and `ui.__pui_mount`.
    pub fn install(&mut self, runtime: &mut Runtime) -> Result<(), DriverError> {
        if self.installed {
            return Err(DriverError::AlreadyInstalled);
        }

        // Eagerly materialize ArrayBuffer & TypedArray intrinsics so per-frame
        // input buffers and byte deliveries never hit uninitialized lazy slots.
        runtime.ensure_intrinsic(Intrinsic::ArrayBufferPrototype)?;
        runtime.ensure_intrinsic(Intrinsic::Uint32ArrayPrototype)?;
        runtime.ensure_intrinsic(Intrinsic::Int32ArrayPrototype)?;
        runtime.ensure_intrinsic(Intrinsic::Uint8ArrayPrototype)?;

        let (vw, vh) = self.viewport;
        let tick_hz = self.tick_hz;
        let shared = Rc::clone(&self.shared);

        let (ui_handle, ports_handle) =
            runtime.scope(|scope| -> Result<(Handle, Handle), DriverError> {
                let ui_obj = scope.new_object()?;
                let viewport_obj = scope.new_object()?;
                scope
                    .set_str(viewport_obj.get(), "w", Value::int32(vw))
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "install", t))?;
                scope
                    .set_str(viewport_obj.get(), "h", Value::int32(vh))
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "install", t))?;
                scope
                    .set_str(ui_obj.get(), "__viewport", viewport_obj.as_value().get())
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "install", t))?;

                let hz_val = i32::try_from(tick_hz)
                    .map_or_else(|_| Value::number(f64::from(tick_hz)), Value::int32);
                scope
                    .set_str(ui_obj.get(), "__tickHz", hz_val)
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "install", t))?;

                let ports_obj = scope.new_object()?;
                scope
                    .set_str(ui_obj.get(), "__pui_ports", ports_obj.as_value().get())
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "install", t))?;

                // Bind every Protocol v1 host operation onto `ui`.
                bind_ui_fn(scope, ui_obj.get(), "createNode", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let raw_type = arg_to_i32(cx, call, 0)?;
                        let kind = u8::try_from(raw_type)
                            .ok()
                            .filter(|&k| NodeType::from_u8(k).is_some())
                            .ok_or_else(|| {
                                host_err_throw(cx, UiHostError::InvalidNodeType(raw_type as u8))
                            })?;
                        let id = s.borrow_mut().backend.create_node(kind);
                        Ok(u32_to_js_val(id))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "destroyNode", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let res = s.borrow_mut().backend.destroy_node(id);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "insertBefore", 3, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let parent = arg_to_u32(cx, call, 0)?;
                        let child = arg_to_u32(cx, call, 1)?;
                        let anchor = if call.argc() > 2 && !call.arg(cx, 2).is_undefined() {
                            arg_to_u32(cx, call, 2)?
                        } else {
                            0
                        };
                        let res = s.borrow_mut().backend.insert_before(parent, child, anchor);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "removeChild", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let parent = arg_to_u32(cx, call, 0)?;
                        let child = arg_to_u32(cx, call, 1)?;
                        let res = s.borrow_mut().backend.remove_child(parent, child);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setStyle", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let style_id = arg_to_i32(cx, call, 1)?;
                        let res = s.borrow_mut().backend.set_style(id, style_id);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setProp", 3, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let raw_prop = arg_to_u32(cx, call, 1)?;
                        let value = arg_to_f64(cx, call, 2)?;
                        let prop_id = u16::try_from(raw_prop)
                            .map_err(|_| range_err_throw(cx, "propId out of u16 range"))?;
                        let res = s.borrow_mut().backend.set_prop(id, prop_id, value);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "animate", 6, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let raw_prop = arg_to_u32(cx, call, 1)?;
                        let to = arg_to_f64(cx, call, 2)?;
                        let dur_ms = if call.argc() > 3 && !call.arg(cx, 3).is_undefined() {
                            arg_to_u32(cx, call, 3)?
                        } else {
                            150
                        };
                        let easing = if call.argc() > 4 && !call.arg(cx, 4).is_undefined() {
                            u8::try_from(arg_to_u32(cx, call, 4)?).unwrap_or(3)
                        } else {
                            3
                        };
                        let delay_ms = if call.argc() > 5 && !call.arg(cx, 5).is_undefined() {
                            arg_to_u32(cx, call, 5)?
                        } else {
                            0
                        };
                        let prop_id = u16::try_from(raw_prop)
                            .map_err(|_| range_err_throw(cx, "propId out of u16 range"))?;
                        let res = s
                            .borrow_mut()
                            .backend
                            .animate(id, prop_id, to, dur_ms, easing, delay_ms);
                        res.map(Value::int32).map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "cancelAnim", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let anim_id = arg_to_i32(cx, call, 0)?;
                        let res = s.borrow_mut().backend.cancel_anim(anim_id);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setText", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let text = arg_to_rust_string(cx, call, 1)?;
                        let res = s.borrow_mut().backend.set_text(id, &text);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "replaceText", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let text = arg_to_rust_string(cx, call, 1)?;
                        let res = s.borrow_mut().backend.replace_text(id, &text);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setImage", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let texture = arg_to_i32(cx, call, 1)?;
                        let res = s.borrow_mut().backend.set_image(id, texture);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setMesh", 3, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let texture = arg_to_i32(cx, call, 1)?;
                        let arg = call.arg(cx, 2);
                        let res = if arg.is_undefined() || arg.is_null() {
                            s.borrow_mut().backend.set_mesh(id, texture, &[])
                        } else {
                            let Some(obj) = arg.as_object() else {
                                return Err(type_err_throw(
                                    cx,
                                    "setMesh expects an ArrayBuffer or buffer view",
                                ));
                            };
                            if let Some(bytes) = cx.array_buffer_bytes(obj) {
                                s.borrow_mut().backend.set_mesh(id, texture, bytes)
                            } else if let Some((kind, buf_id, byte_offset, len_opt)) =
                                cx.typed_array_view(obj)
                            {
                                let Some(bytes) = cx.array_buffer_bytes(buf_id) else {
                                    return Err(type_err_throw(cx, "setMesh buffer is detached"));
                                };
                                let byte_len = match len_opt {
                                    Some(len) => len.saturating_mul(kind.size()),
                                    None => {
                                        let Some(rem) = bytes.len().checked_sub(byte_offset) else {
                                            return Err(range_err_throw(
                                                cx,
                                                "setMesh view out of bounds",
                                            ));
                                        };
                                        rem - (rem % kind.size())
                                    }
                                };
                                let Some(end) = byte_offset.checked_add(byte_len) else {
                                    return Err(range_err_throw(cx, "setMesh view out of bounds"));
                                };
                                let Some(slice) = bytes.get(byte_offset..end) else {
                                    return Err(range_err_throw(cx, "setMesh view out of bounds"));
                                };
                                s.borrow_mut().backend.set_mesh(id, texture, slice)
                            } else if let Some((buf_id, byte_offset, len_opt)) =
                                cx.data_view_view(obj)
                            {
                                let Some(bytes) = cx.array_buffer_bytes(buf_id) else {
                                    return Err(type_err_throw(
                                        cx,
                                        "setMesh DataView buffer is detached",
                                    ));
                                };
                                let byte_len = match len_opt {
                                    Some(len) => len,
                                    None => {
                                        let Some(rem) = bytes.len().checked_sub(byte_offset) else {
                                            return Err(range_err_throw(
                                                cx,
                                                "setMesh DataView out of bounds",
                                            ));
                                        };
                                        rem
                                    }
                                };
                                let Some(end) = byte_offset.checked_add(byte_len) else {
                                    return Err(range_err_throw(
                                        cx,
                                        "setMesh DataView out of bounds",
                                    ));
                                };
                                let Some(slice) = bytes.get(byte_offset..end) else {
                                    return Err(range_err_throw(
                                        cx,
                                        "setMesh DataView out of bounds",
                                    ));
                                };
                                s.borrow_mut().backend.set_mesh(id, texture, slice)
                            } else {
                                return Err(type_err_throw(
                                    cx,
                                    "setMesh expects an ArrayBuffer or buffer view",
                                ));
                            }
                        };
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setFocus", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let res = s.borrow_mut().backend.set_focus(id);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setActive", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let on = cx.to_boolean(call.arg(cx, 1));
                        let res = s.borrow_mut().backend.set_active(id, on);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setDebugName", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let name = arg_to_rust_string(cx, call, 1)?;
                        let res = s.borrow_mut().backend.set_debug_name(id, &name);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setNodeBounds", 5, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let x = arg_to_i32(cx, call, 1)?;
                        let y = arg_to_i32(cx, call, 2)?;
                        let w = arg_to_i32(cx, call, 3)?;
                        let h = arg_to_i32(cx, call, 4)?;
                        s.borrow_mut().backend.set_node_bounds(id, x, y, w, h);
                        Ok(Value::UNDEFINED)
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "hitTest", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let x = arg_to_i32(cx, call, 0)?;
                        let y = arg_to_i32(cx, call, 1)?;
                        let hit = s.borrow().backend.hit_test(x, y);
                        Ok(u32_to_js_val(hit))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "hitTestBounds", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let x = arg_to_i32(cx, call, 0)?;
                        let y = arg_to_i32(cx, call, 1)?;
                        let hit = s.borrow().backend.hit_test_bounds(x, y);
                        Ok(u32_to_js_val(hit))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "getNodeBounds", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let bounds = s.borrow().backend.get_node_bounds(id);
                        if call.argc() >= 2
                            && !call.arg(cx, 1).is_undefined()
                            && !call.arg(cx, 1).is_null()
                        {
                            let out_arg = call.arg(cx, 1);
                            let Some(out_obj) = out_arg.as_object() else {
                                return Err(type_err_throw(
                                    cx,
                                    "getNodeBounds output must be an Int32Array",
                                ));
                            };
                            let Some((ElementKind::Int32, buf_id, byte_offset, Some(len))) =
                                cx.typed_array_view(out_obj)
                            else {
                                return Err(type_err_throw(
                                    cx,
                                    "getNodeBounds output must be an attached Int32Array",
                                ));
                            };
                            if len < 4 {
                                return Err(range_err_throw(
                                    cx,
                                    "getNodeBounds output Int32Array needs length >= 4",
                                ));
                            }
                            let Some((x, y, w, h)) = bounds else {
                                return Ok(Value::FALSE);
                            };
                            let mut raw = [0u8; 16];
                            raw[0..4].copy_from_slice(&x.to_le_bytes());
                            raw[4..8].copy_from_slice(&y.to_le_bytes());
                            raw[8..12].copy_from_slice(&w.to_le_bytes());
                            raw[12..16].copy_from_slice(&h.to_le_bytes());
                            cx.array_buffer_write(buf_id, byte_offset, &raw)?;
                            return Ok(Value::TRUE);
                        }
                        let Some((x, y, w, h)) = bounds else {
                            return Ok(Value::NULL);
                        };
                        cx.scope(|inner| -> Result<Value, Throw> {
                            let obj = inner
                                .new_object()
                                .map_err(|e| heap_err_throw(inner.cx(), e))?;
                            for (k, v) in [("x", x), ("y", y), ("w", w), ("h", h)] {
                                inner.define_own_str(
                                    obj.get(),
                                    k,
                                    &crate::PropertyDescriptor {
                                        value: Some(Value::int32(v)),
                                        get: None,
                                        set: None,
                                        writable: Some(true),
                                        enumerable: Some(true),
                                        configurable: Some(true),
                                    },
                                )?;
                            }
                            Ok(obj.as_value().get())
                        })
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "measureText", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let text = arg_to_rust_string(cx, call, 0)?;
                        let font_slot = if call.argc() > 1 && !call.arg(cx, 1).is_undefined() {
                            let raw = arg_to_u32(cx, call, 1)?;
                            u16::try_from(raw).unwrap_or(u16::MAX)
                        } else {
                            0
                        };
                        let width = s.borrow().backend.measure_text(&text, font_slot);
                        Ok(Value::number(width))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "loadStyles", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let arg = call.arg(cx, 0);
                        let Some(obj) = arg.as_object() else {
                            return Err(type_err_throw(
                                cx,
                                "loadStyles expects an ArrayBuffer or buffer view",
                            ));
                        };
                        let res = if let Some(bytes) = cx.array_buffer_bytes(obj) {
                            s.borrow_mut().backend.load_styles(bytes)
                        } else if let Some((kind, buf_id, byte_offset, Some(len))) =
                            cx.typed_array_view(obj)
                        {
                            let byte_len = len.saturating_mul(kind.size());
                            let Some(bytes) = cx.array_buffer_bytes(buf_id) else {
                                return Err(type_err_throw(cx, "loadStyles buffer is detached"));
                            };
                            let Some(slice) = bytes.get(byte_offset..byte_offset + byte_len) else {
                                return Err(range_err_throw(cx, "loadStyles view out of bounds"));
                            };
                            s.borrow_mut().backend.load_styles(slice)
                        } else if let Some((buf_id, byte_offset, Some(byte_len))) =
                            cx.data_view_view(obj)
                        {
                            let Some(bytes) = cx.array_buffer_bytes(buf_id) else {
                                return Err(type_err_throw(
                                    cx,
                                    "loadStyles DataView buffer is detached",
                                ));
                            };
                            let Some(slice) = bytes.get(byte_offset..byte_offset + byte_len) else {
                                return Err(range_err_throw(
                                    cx,
                                    "loadStyles DataView out of bounds",
                                ));
                            };
                            s.borrow_mut().backend.load_styles(slice)
                        } else {
                            return Err(type_err_throw(
                                cx,
                                "loadStyles expects an attached ArrayBuffer or view",
                            ));
                        };
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "__styleId", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let class_str = arg_to_rust_string(cx, call, 0)?;
                        let id = s.borrow_mut().backend.intern_style_class(&class_str);
                        Ok(Value::int32(id))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "flushCommands", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let buf_arg = call.arg(cx, 0);
                        let Some(obj) = buf_arg.as_object() else {
                            return Err(type_err_throw(cx, "flushCommands expects an Int32Array"));
                        };
                        let explicit_words = if call.argc() >= 2 && !call.arg(cx, 1).is_undefined()
                        {
                            let n = arg_to_i32(cx, call, 1)?;
                            if n < 0 {
                                return Err(range_err_throw(
                                    cx,
                                    "flushCommands word count must be >= 0",
                                ));
                            }
                            Some(n as usize)
                        } else {
                            None
                        };
                        let Some((ElementKind::Int32, buf_id, byte_offset, Some(elem_len))) =
                            cx.typed_array_view(obj)
                        else {
                            return Err(type_err_throw(
                                cx,
                                "flushCommands expects an attached Int32Array",
                            ));
                        };
                        let word_len = match explicit_words {
                            Some(n) if n <= elem_len => n,
                            Some(_) => {
                                return Err(range_err_throw(
                                    cx,
                                    "flushCommands word count exceeds Int32Array length",
                                ));
                            }
                            None => elem_len,
                        };
                        let Some(raw_bytes) = cx.array_buffer_bytes(buf_id) else {
                            return Err(type_err_throw(
                                cx,
                                "flushCommands Int32Array buffer is detached",
                            ));
                        };
                        let byte_end = byte_offset.saturating_add(word_len.saturating_mul(4));
                        let Some(slice) = raw_bytes.get(byte_offset..byte_end) else {
                            return Err(range_err_throw(cx, "flushCommands view out of bounds"));
                        };
                        let res = {
                            let mut guard = s.borrow_mut();
                            let state = &mut *guard;
                            state.flush_calls += 1;
                            state.cmd_scratch.clear();
                            if state.cmd_scratch.capacity() < word_len {
                                state
                                    .cmd_scratch
                                    .reserve(word_len - state.cmd_scratch.capacity());
                            }
                            for &chunk in slice.as_chunks::<4>().0 {
                                state.cmd_scratch.push(i32::from_le_bytes(chunk));
                            }
                            state.backend.flush_command_buffer(&state.cmd_scratch)
                        };
                        res.map(u32_to_js_val).map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "setTextRetaining", 2, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let id = arg_to_u32(cx, call, 0)?;
                        let text = arg_to_rust_string(cx, call, 1)?;
                        let res = s.borrow_mut().backend.set_text(id, &text);
                        res.map(|()| Value::UNDEFINED)
                            .map_err(|e| host_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "checksumHex", 0, {
                    let s = Rc::clone(&shared);
                    move |cx, _call| {
                        let ck = s.borrow().backend.scene_checksum();
                        let hex = alloc::format!("0x{ck:016x}");
                        cx.new_string(&hex).map_err(|e| heap_err_throw(cx, e))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "ops", 0, {
                    let s = Rc::clone(&shared);
                    move |_cx, _call| {
                        let cnt = s.borrow().backend.host_op_count();
                        Ok(Value::number(cnt as f64))
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "reset", 0, {
                    let s = Rc::clone(&shared);
                    move |_cx, _call| {
                        s.borrow_mut().backend.reset_scene();
                        Ok(Value::UNDEFINED)
                    }
                })?;

                bind_ui_fn(scope, ui_obj.get(), "__pui_mount", 1, {
                    let s = Rc::clone(&shared);
                    move |cx, call| {
                        let app_val = call.arg(cx, 0);
                        if !app_val.is_any_object() {
                            return Err(type_err_throw(
                                cx,
                                "ui.__pui_mount expects an application object",
                            ));
                        }
                        let already = {
                            let mut state = s.borrow_mut();
                            state.mount_count += 1;
                            state.mount_count > 1
                        };
                        if already {
                            return Err(type_err_throw(
                                cx,
                                "ui.__pui_mount must be called exactly once",
                            ));
                        }
                        let handle = cx.hold(app_val);
                        s.borrow_mut().app_handle = Some(handle);
                        Ok(Value::UNDEFINED)
                    }
                })?;

                let global = scope.global_object();
                scope
                    .set_str(global, "ui", ui_obj.as_value().get())
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "install", t))?;

                let ui_h = scope.hold(ui_obj.as_value().get());
                let ports_h = scope.hold(ports_obj.as_value().get());
                Ok((ui_h, ports_h))
            })?;

        self.ui_handle = Some(ui_handle);
        self.ports_handle = Some(ports_handle);
        self.installed = true;

        let queued = core::mem::take(&mut self.queued_ports);
        for (name, port) in queued {
            self.install_native_port_now(runtime, &name, &port)?;
        }
        Ok(())
    }

    fn install_native_port_now(
        &mut self,
        runtime: &mut Runtime,
        name: &str,
        port: &NativePort,
    ) -> Result<(), DriverError> {
        let ports_handle = self.ports_handle.ok_or(DriverError::NotInstalled)?;
        let ports_obj = runtime
            .held(ports_handle)
            .as_object()
            .expect("ui.__pui_ports is an object");
        runtime.scope(|scope| -> Result<(), DriverError> {
            let impl_obj = scope.new_object()?;
            for (fn_name, length, body) in &port.methods {
                let func =
                    scope
                        .cx()
                        .new_host_function(fn_name, *length, false, &[], Rc::clone(body))?;
                let rooted_fn = scope.root_object(func);
                scope
                    .set_str(impl_obj.get(), fn_name, rooted_fn.as_value().get())
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "register_port", t))?;
            }
            scope
                .set_str(ports_obj, name, impl_obj.as_value().get())
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "register_port", t))?;
            Ok(())
        })
    }

    /// Mounts the registered Protocol v1 application:
    /// 1. Verifies `ui.__pui_mount(app)` was called once with `app.version === 1`.
    /// 2. Calls `model = app.init()` and installs it as the runtime's linear root.
    /// 3. Calls `app.view(root)` (borrowing).
    /// 4. Calls `app.checkpoint(root)` (borrowing).
    /// 5. Calls `wake = app.post()`.
    /// 6. Drains pending promise microtask jobs.
    pub fn mount(&mut self, runtime: &mut Runtime) -> Result<(), DriverError> {
        self.mount_inner(runtime, None, None, None).map(|_| ())
    }

    /// Hot-reload mount variant: decodes `encoded_model` via `app.decode(text)`
    /// instead of calling `app.init()`, installs the decoded model as the
    /// linear root, and runs initial `view`, `checkpoint`, `post`, and job drain.
    pub fn mount_with_encoded_model(
        &mut self,
        runtime: &mut Runtime,
        encoded_model: &str,
    ) -> Result<(), DriverError> {
        self.mount_inner(runtime, None, Some(encoded_model), None)
            .map(|_| ())
    }

    /// State-preserving reload mount (`Quality & Tooling §3`):
    /// - if `app.schema == previous_schema`, decodes `previous_encoded` via `app.decode`;
    /// - else if `app.migrate` is present, migrates via `app.migrate(previous_schema, previous_encoded)`;
    /// - else starts fresh from `app.init()` and reports [`ReloadDisposition::FallbackInitNoMigrate`].
    pub fn mount_with_reload(
        &mut self,
        runtime: &mut Runtime,
        previous_schema: &str,
        previous_encoded: &str,
    ) -> Result<ReloadDisposition, DriverError> {
        self.mount_inner(runtime, Some(previous_schema), Some(previous_encoded), None)
    }

    /// Capture an [`AppReplacementSnapshot`] at a frame boundary before replacing the application
    /// underneath its live state (`Design D22`, `Implementation §13` Step 1):
    /// borrows the linear root to encode the model text and snapshots any numeric workspaces (`buffer(...)`).
    pub fn capture_replacement_snapshot(
        &mut self,
        runtime: &mut Runtime,
    ) -> Result<AppReplacementSnapshot, DriverError> {
        let encoded_model = self.encode_model(runtime)?;
        let workspaces_json = if let Some(snap_h) = self.fn_snapshot_workspaces {
            let app_h = self
                .shared
                .borrow()
                .app_handle
                .ok_or(DriverError::NotRegistered)?;
            runtime.scope(|scope| -> Result<Option<String>, DriverError> {
                let app_val = scope.cx().held(app_h);
                let snap_fn = scope.cx().held(snap_h);
                let res = scope
                    .call(snap_fn, app_val, &[])
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "snapshotWorkspaces", t))?;
                if res.get().is_undefined() || res.get().is_null() {
                    Ok(None)
                } else {
                    let s = scope.cx().to_string(res.get()).map_err(|t| {
                        throw_to_driver_error_cx(scope.cx(), "snapshotWorkspaces", t)
                    })?;
                    Ok(Some(scope.cx().string_lossy(s).unwrap_or_default()))
                }
            })?
        } else {
            None
        };
        Ok(AppReplacementSnapshot {
            schema: self.schema.clone(),
            encoded_model,
            workspaces_json,
        })
    }

    /// Mount a newly loaded application image into a fresh runtime from an [`AppReplacementSnapshot`]
    /// (`Design D22`, `Implementation §13` Steps 3–4):
    /// compares structure hashes, decodes or migrates (or falls back to `init()` with a notice),
    /// restores preserved numeric workspaces when state was kept, and mounts the full UI + subscriptions.
    pub fn mount_from_replacement_snapshot(
        &mut self,
        runtime: &mut Runtime,
        snapshot: &AppReplacementSnapshot,
    ) -> Result<ReloadDisposition, DriverError> {
        self.mount_inner(
            runtime,
            Some(&snapshot.schema),
            Some(&snapshot.encoded_model),
            snapshot.workspaces_json.as_deref(),
        )
    }

    fn mount_inner(
        &mut self,
        runtime: &mut Runtime,
        previous_schema: Option<&str>,
        initial_encoded: Option<&str>,
        initial_workspaces_json: Option<&str>,
    ) -> Result<ReloadDisposition, DriverError> {
        if !self.installed {
            return Err(DriverError::NotInstalled);
        }
        if self.mounted {
            return Err(DriverError::AlreadyMounted);
        }
        let (mount_count, app_handle) = {
            let state = self.shared.borrow();
            (state.mount_count, state.app_handle)
        };
        if mount_count == 0 {
            return Err(DriverError::NotRegistered);
        }
        if mount_count > 1 {
            return Err(DriverError::MultipleRegistrations(mount_count));
        }
        let app_handle = app_handle.ok_or(DriverError::NotRegistered)?;

        // Inspect and bind `app` members inside a GC-safe lexical RootScope.
        let disposition = runtime.scope(|scope| -> Result<ReloadDisposition, DriverError> {
            let app_val = scope.cx().held(app_handle);
            let app_obj = scope
                .cx()
                .to_object(app_val)
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount", t))?;
            let rooted_app = scope.root_object(app_obj);

            let ver_val = scope
                .get_str(rooted_app.get(), "version")
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount.version", t))?;
            let version = ver_val
                .get()
                .as_int32()
                .or_else(|| {
                    if ver_val.get().is_double() {
                        let f = f64::from_bits(ver_val.get().bits());
                        if f == 1.0 { Some(1) } else { Some(f as i32) }
                    } else {
                        None
                    }
                })
                .unwrap_or(-1);
            if version != PROTOCOL_VERSION as i32 {
                return Err(DriverError::UnsupportedVersion(version));
            }

            let schema_val = scope
                .get_str(rooted_app.get(), "schema")
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount.schema", t))?;
            self.schema = if schema_val.get().is_undefined() || schema_val.get().is_null() {
                String::new()
            } else if let Some(s) = scope.cx().string_lossy(schema_val.get()) {
                s
            } else {
                let s_val = scope
                    .cx()
                    .to_string(schema_val.get())
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount.schema", t))?;
                scope.cx().string_lossy(s_val).unwrap_or_default()
            };

            if self.dev_atomic_override.is_none() {
                let dev_atomic_val = scope
                    .get_str(rooted_app.get(), "devAtomic")
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount.devAtomic", t))?;
                if let Some(enabled) = dev_atomic_val.get().as_bool() {
                    self.dev_atomic_mode = enabled;
                }
            }

            self.fn_init = Some(extract_required_method(scope, rooted_app.get(), "init")?);
            self.fn_pre = Some(extract_required_method(scope, rooted_app.get(), "pre")?);
            self.fn_step = Some(extract_required_method(scope, rooted_app.get(), "step")?);
            self.fn_view = Some(extract_required_method(scope, rooted_app.get(), "view")?);
            self.fn_post = Some(extract_required_method(scope, rooted_app.get(), "post")?);
            self.fn_checkpoint = extract_optional_method(scope, rooted_app.get(), "checkpoint")?;
            self.fn_recover = extract_optional_method(scope, rooted_app.get(), "recover")?;
            self.fn_deliver = extract_optional_method(scope, rooted_app.get(), "deliver")?;
            self.fn_encode = extract_optional_method(scope, rooted_app.get(), "encode")?;
            self.fn_decode = extract_optional_method(scope, rooted_app.get(), "decode")?;
            self.fn_migrate = extract_optional_method(scope, rooted_app.get(), "migrate")?;
            self.fn_snapshot_workspaces =
                extract_optional_method(scope, rooted_app.get(), "snapshotWorkspaces")?;
            self.fn_restore_workspaces =
                extract_optional_method(scope, rooted_app.get(), "restoreWorkspaces")?;
            self.fn_devtools =
                extract_optional_method(scope, rooted_app.get(), "__pui_devtoolsSnapshot")?;
            self.fn_q_len = extract_optional_method(scope, rooted_app.get(), "__pui_qLen")?;
            self.fn_on_view_err =
                extract_optional_method(scope, rooted_app.get(), "__pui_onViewErr")?;
            self.active_view_error_node = None;

            // Step 2: build initial model (`init()`, `decode(encoded)`, or `migrate(prev_schema, encoded)`),
            // root it across `set_linear_state_cloned`, and install as linear root.
            let (init_model, disp) = match (previous_schema, initial_encoded) {
                (_, None) => {
                    let init_fn = scope.cx().held(self.fn_init.expect("checked"));
                    let m = scope
                        .call(init_fn, app_val, &[])
                        .map_err(|t| throw_to_driver_error_cx(scope.cx(), "init", t))?;
                    (m, ReloadDisposition::FreshInit)
                }
                (None, Some(encoded)) => {
                    let decode_h = self.fn_decode.ok_or(DriverError::MissingMethod("decode"))?;
                    let decode_fn = scope.cx().held(decode_h);
                    let enc_str = scope.new_string(encoded)?;
                    let m = scope
                        .call(decode_fn, app_val, &[enc_str.get()])
                        .map_err(|t| throw_to_driver_error_cx(scope.cx(), "decode", t))?;
                    (m, ReloadDisposition::DecodedSameSchema)
                }
                (Some(prev_s), Some(encoded)) if prev_s == self.schema => {
                    let decode_h = self.fn_decode.ok_or(DriverError::MissingMethod("decode"))?;
                    let decode_fn = scope.cx().held(decode_h);
                    let enc_str = scope.new_string(encoded)?;
                    let m = scope
                        .call(decode_fn, app_val, &[enc_str.get()])
                        .map_err(|t| throw_to_driver_error_cx(scope.cx(), "decode", t))?;
                    (m, ReloadDisposition::DecodedSameSchema)
                }
                (Some(prev_s), Some(encoded)) => {
                    if let Some(mig_h) = self.fn_migrate {
                        let mig_fn = scope.cx().held(mig_h);
                        let prev_str = scope.new_string(prev_s)?;
                        let enc_str = scope.new_string(encoded)?;
                        let m = scope
                            .call(mig_fn, app_val, &[prev_str.get(), enc_str.get()])
                            .map_err(|t| throw_to_driver_error_cx(scope.cx(), "migrate", t))?;
                        (m, ReloadDisposition::MigratedFromOldSchema)
                    } else {
                        let init_fn = scope.cx().held(self.fn_init.expect("checked"));
                        let m = scope
                            .call(init_fn, app_val, &[])
                            .map_err(|t| throw_to_driver_error_cx(scope.cx(), "init", t))?;
                        (m, ReloadDisposition::FallbackInitNoMigrate)
                    }
                }
            };
            scope.set_linear_state_cloned(init_model.get())?;

            // Restore preserved numeric workspaces (`D22`, `Implementation §13`) before initial `view`
            // whenever state was preserved (same schema decode or migration).
            if let (
                Some(ws_json),
                Some(rest_h),
                ReloadDisposition::DecodedSameSchema | ReloadDisposition::MigratedFromOldSchema,
            ) = (initial_workspaces_json, self.fn_restore_workspaces, disp)
            {
                let rest_fn = scope.cx().held(rest_h);
                let ws_str = scope.new_string(ws_json)?;
                scope
                    .call(rest_fn, app_val, &[ws_str.get()])
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "restoreWorkspaces", t))?;
            }

            // Step 3: `app.view(root)`, borrowing.
            let view_fn = scope.cx().held(self.fn_view.expect("checked"));
            let root = scope.linear_state();
            if let Err(v_throw) = scope.call_borrow(view_fn, Value::UNDEFINED, root) {
                if self.fn_q_len.is_some() {
                    let msg = extract_view_error_message_cx(scope.cx(), v_throw.0);
                    let has_cb = if let Some(cb_h) = self.fn_on_view_err {
                        let cb_fn = scope.cx().held(cb_h);
                        let msg_v = scope.new_string(&msg)?;
                        let _ = scope.call(cb_fn, app_val, &[msg_v.get(), Value::TRUE]);
                        true
                    } else {
                        false
                    };
                    if !has_cb && is_pui_error_code(&msg) {
                        return Err(throw_to_driver_error_cx(scope.cx(), "mount.view", v_throw));
                    }
                    self.paint_view_error_screen(&msg);
                } else {
                    return Err(throw_to_driver_error_cx(scope.cx(), "mount.view", v_throw));
                }
            }

            // Step 4: `app.checkpoint(root)`, borrowing.
            if let Some(cp_h) = self.fn_checkpoint {
                let cp_fn = scope.cx().held(cp_h);
                let root = scope.linear_state();
                scope
                    .call_borrow(cp_fn, Value::UNDEFINED, root)
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount.checkpoint", t))?;
            }

            // Step 5: `wake = app.post()`.
            let post_fn = scope.cx().held(self.fn_post.expect("checked"));
            let wake_val = scope
                .call(post_fn, app_val, &[])
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount.post", t))?;
            self.next_wake = value_to_wake_i64(scope.cx(), wake_val.get())
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "mount.post", t))?;
            Ok(disp)
        })?;

        // Step 6: drain pending promise jobs.
        let _ = drain_pending_jobs(runtime)?;

        self.mounted = true;
        if self.recording {
            let mut tape = Tape::new(self.viewport, self.tick_hz, self.schema.clone());
            tape.initial_checksum = Some(self.scene_checksum());
            self.tape = Some(tape);
        }
        Ok(disposition)
    }

    /// Executes one Protocol v1 frame tick `t`.
    ///
    /// When there is no input activity (including button-release edges), no
    /// pending port deliveries, and `t` is strictly before `next_wake` (or
    /// `next_wake < 0`), returns immediately with `skipped_idle: true` without
    /// entering JavaScript.
    pub fn tick(
        &mut self,
        runtime: &mut Runtime,
        input: TickInput,
    ) -> Result<TickOutcome, DriverError> {
        if !self.mounted {
            return Err(DriverError::NotMounted);
        }

        let button_edge = input.buttons != self.last_buttons;
        let has_input = input.has_activity() || button_edge;
        let wake_due = self.next_wake >= 0 && (input.tick as i64) >= self.next_wake;

        if !has_input && self.pending_deliveries.is_empty() && !wake_due {
            let outcome = TickOutcome {
                tick: input.tick,
                skipped_idle: true,
                flags: 0,
                did_step: false,
                did_view: false,
                did_checkpoint: false,
                deliveries_processed: 0,
                recovered_from_error: false,
                step_error: None,
                view_error: None,
                next_wake: self.next_wake,
                jobs_executed: 0,
            };
            if self.recording
                && let Some(tape) = &mut self.tape
            {
                tape.frames.push(TapeFrame {
                    tick: input.tick,
                    buttons: input.buttons,
                    touches: input.touches,
                    hits: input.hits,
                    deliveries: Vec::new(),
                    expected_checksum: self.shared.borrow().backend.scene_checksum(),
                });
            }
            return Ok(outcome);
        }

        self.last_buttons = input.buttons;
        let app_handle = self
            .shared
            .borrow()
            .app_handle
            .ok_or(DriverError::NotRegistered)?;
        let app_val = runtime.held(app_handle);

        // Step 1: deliver finished native requests with `app.deliver(request, ok, value)`.
        let mut recorded_deliveries = if self.recording {
            Vec::with_capacity(self.pending_deliveries.len())
        } else {
            Vec::new()
        };
        let mut deliveries_processed = 0u32;
        if !self.pending_deliveries.is_empty() {
            let deliver_h = self
                .fn_deliver
                .ok_or(DriverError::MissingMethod("deliver"))?;
            while let Some(item) = self.pending_deliveries.pop_front() {
                if self.recording {
                    recorded_deliveries.push(TapeDelivery {
                        request_id: item.request_id,
                        ok: item.ok,
                        value: item.value.clone(),
                    });
                }
                runtime.scope(|scope| -> Result<(), DriverError> {
                    let deliver_fn = scope.cx().held(deliver_h);
                    let req_val = u32_to_js_val(item.request_id);
                    let ok_val = Value::bool(item.ok);
                    let payload = materialize_delivery_value(scope, &item.value)?;
                    scope
                        .call(deliver_fn, app_val, &[req_val, ok_val, payload])
                        .map_err(|t| throw_to_driver_error_cx(scope.cx(), "deliver", t))?;
                    Ok(())
                })?;
                deliveries_processed += 1;
            }
        }

        // Step 2: `flags = app.pre(tick, buttons, touches, hits)`.
        let pre_fn = runtime.held(self.fn_pre.expect("mounted"));
        let tick_val = i32::try_from(input.tick)
            .map_or_else(|_| Value::number(input.tick as f64), Value::int32);
        let btn_val = u32_to_js_val(input.buttons);

        let flags = if input.touches.is_empty() {
            let raw = runtime
                .call(
                    pre_fn,
                    app_val,
                    &[tick_val, btn_val, Value::NULL, Value::NULL],
                )
                .map_err(|t| throw_to_driver_error(runtime, "pre", t))?;
            value_to_u32_flags(runtime, raw)?
        } else if input.touches.len() <= MAX_CACHED_TOUCH_ARITY {
            let (touches_val, hits_val) =
                self.prepare_cached_touch_arrays(runtime, &input.touches, &input.hits)?;
            let raw = runtime
                .call(pre_fn, app_val, &[tick_val, btn_val, touches_val, hits_val])
                .map_err(|t| throw_to_driver_error(runtime, "pre", t))?;
            value_to_u32_flags(runtime, raw)?
        } else {
            let raw = runtime.scope(|scope| -> Result<Value, DriverError> {
                let (t_obj, h_obj) =
                    allocate_ephemeral_touch_arrays(scope.cx(), &input.touches, &input.hits)
                        .map_err(|t| throw_to_driver_error_cx(scope.cx(), "pre.touches", t))?;
                let t_root = scope.root_object(t_obj);
                let h_root = scope.root_object(h_obj);
                let res = scope
                    .call(
                        pre_fn,
                        app_val,
                        &[
                            tick_val,
                            btn_val,
                            t_root.as_value().get(),
                            h_root.as_value().get(),
                        ],
                    )
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "pre", t))?;
                Ok(res.get())
            })?;
            value_to_u32_flags(runtime, raw)?
        };

        let mut did_step = false;
        let mut did_view = false;
        let mut did_checkpoint = false;
        let mut recovered_from_error = false;
        let mut step_error = None;
        let mut view_error = None;
        let mut painted_by_recovery = false;

        // Step 3: if bit 0, `root = app.step(root)` (owning linear call!).
        if (flags & PRE_FLAG_STEP) != 0 {
            did_step = true;
            let step_fn = runtime.held(self.fn_step.expect("mounted"));

            if self.dev_atomic_mode {
                let snapshot_workspaces_now =
                    |runtime: &mut Runtime,
                     snap_h: Option<Handle>|
                     -> Result<Option<String>, DriverError> {
                        let Some(snap_h) = snap_h else {
                            return Ok(None);
                        };
                        runtime.scope(|scope| -> Result<Option<String>, DriverError> {
                            let snap_fn = scope.cx().held(snap_h);
                            let raw = scope.call(snap_fn, app_val, &[]).map_err(|t| {
                                throw_to_driver_error_cx(scope.cx(), "snapshotWorkspaces", t)
                            })?;
                            let s = scope.cx().to_string(raw.get()).map_err(|t| {
                                throw_to_driver_error_cx(scope.cx(), "snapshotWorkspaces", t)
                            })?;
                            Ok(Some(scope.cx().string_lossy(s).unwrap_or_default()))
                        })
                    };
                let restore_workspaces_now = |runtime: &mut Runtime,
                                              rest_h: Option<Handle>,
                                              ws_json: Option<&str>|
                 -> Result<(), DriverError> {
                    let (Some(rest_h), Some(ws_json)) = (rest_h, ws_json) else {
                        return Ok(());
                    };
                    runtime.scope(|scope| -> Result<(), DriverError> {
                        let rest_fn = scope.cx().held(rest_h);
                        let arg = scope.new_string(ws_json)?;
                        let _ = scope.call(rest_fn, app_val, &[arg.get()]).map_err(|t| {
                            throw_to_driver_error_cx(scope.cx(), "restoreWorkspaces", t)
                        })?;
                        Ok(())
                    })
                };

                if let Some(qlen_h) = self.fn_q_len {
                    // Per-transaction atomic mode for AOT apps: each queued transaction
                    // snapshots workspaces + deep-clones the linear root independently so
                    // an earlier committed same-frame transaction is preserved when a
                    // later transaction in the same tick throws.
                    let qlen_fn = runtime.held(qlen_h);
                    let to_drain_raw = runtime
                        .call(qlen_fn, app_val, &[])
                        .map_err(|t| throw_to_driver_error(runtime, "qLen", t))?;
                    let to_drain = value_to_u32_flags(runtime, to_drain_raw)?;

                    for _ in 0..to_drain {
                        let ws_backup =
                            snapshot_workspaces_now(runtime, self.fn_snapshot_workspaces)?;
                        if let Err(throw) = runtime.step_linear_atomic(step_fn, &[Value::int32(1)])
                        {
                            let err_msg = format_thrown_value(runtime, throw.0);
                            if let Some(recover_h) = self.fn_recover {
                                runtime.scope(|scope| -> Result<(), DriverError> {
                                    let recover_fn = scope.cx().held(recover_h);
                                    let msg_val = scope.new_string(&err_msg)?;
                                    let _ =
                                        scope.call(recover_fn, app_val, &[msg_val.get()]).map_err(
                                            |t| throw_to_driver_error_cx(scope.cx(), "recover", t),
                                        )?;
                                    Ok(())
                                })?;
                            }
                            restore_workspaces_now(
                                runtime,
                                self.fn_restore_workspaces,
                                ws_backup.as_deref(),
                            )?;
                            view_error = self.call_view_with_boundary(runtime, app_val);
                            did_view = true;
                            recovered_from_error = true;
                            painted_by_recovery = true;
                            step_error = Some(err_msg);
                            break;
                        }
                    }
                } else {
                    // Atomic dev mode (E2) for non-AOT apps: deep-clones the unique linear
                    // root and snapshots workspaces before stepping, restoring both on throw.
                    let ws_backup = snapshot_workspaces_now(runtime, self.fn_snapshot_workspaces)?;
                    if let Err(throw) = runtime.step_linear_atomic(step_fn, &[]) {
                        let err_msg = format_thrown_value(runtime, throw.0);
                        // Notify `app.recover(err_msg)` for error reporting only;
                        // discard its returned model so zero state since checkpoint is lost.
                        if let Some(recover_h) = self.fn_recover {
                            runtime.scope(|scope| -> Result<(), DriverError> {
                                let recover_fn = scope.cx().held(recover_h);
                                let msg_val = scope.new_string(&err_msg)?;
                                let _ = scope.call(recover_fn, app_val, &[msg_val.get()]).map_err(
                                    |t| throw_to_driver_error_cx(scope.cx(), "recover", t),
                                )?;
                                Ok(())
                            })?;
                        }
                        restore_workspaces_now(
                            runtime,
                            self.fn_restore_workspaces,
                            ws_backup.as_deref(),
                        )?;
                        view_error = self.call_view_with_boundary(runtime, app_val);
                        did_view = true;
                        recovered_from_error = true;
                        painted_by_recovery = true;
                        step_error = Some(err_msg);
                    }
                }
            } else {
                let state = runtime.take_linear_state();
                match runtime.call_linear(step_fn, Value::UNDEFINED, state, &[]) {
                    Ok(next_state) => {
                        runtime.set_linear_state(next_state);
                    }
                    Err(throw) => {
                        let err_msg = format_thrown_value(runtime, throw.0);
                        let recover_h = self.fn_recover.ok_or_else(|| {
                            DriverError::StepFailedWithoutRecover(err_msg.clone())
                        })?;
                        runtime.scope(|scope| -> Result<(), DriverError> {
                            let recover_fn = scope.cx().held(recover_h);
                            let msg_val = scope.new_string(&err_msg)?;
                            let recovered = scope
                                .call(recover_fn, app_val, &[msg_val.get()])
                                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "recover", t))?;
                            scope.set_linear_state_cloned(recovered.get())?;
                            Ok(())
                        })?;

                        view_error = self.call_view_with_boundary(runtime, app_val);
                        did_view = true;
                        recovered_from_error = true;
                        painted_by_recovery = true;
                        step_error = Some(err_msg);
                    }
                }
            }
        }

        // Step 4: if (bit 0 || bit 1) and not already painted by step recovery,
        // call `app.view(root)` (borrowing). If `view` throws, root is untouched
        // and execution continues with Step 5!
        if ((flags & (PRE_FLAG_STEP | PRE_FLAG_VIEW)) != 0) && !painted_by_recovery {
            did_view = true;
            view_error = self.call_view_with_boundary(runtime, app_val);
        }

        // Step 5: if bit 2, `app.checkpoint(root)` (borrowing).
        if (flags & PRE_FLAG_CHECKPOINT) != 0
            && let Some(cp_h) = self.fn_checkpoint
        {
            did_checkpoint = true;
            let cp_fn = runtime.held(cp_h);
            let root = runtime.linear_state();
            runtime
                .call_borrow(cp_fn, Value::UNDEFINED, root)
                .map_err(|t| throw_to_driver_error(runtime, "checkpoint", t))?;
        }

        // Step 6: `wake = app.post()`.
        let post_fn = runtime.held(self.fn_post.expect("mounted"));
        let wake_raw = runtime
            .call(post_fn, app_val, &[])
            .map_err(|t| throw_to_driver_error(runtime, "post", t))?;
        self.next_wake = value_to_wake_i64(&mut runtime.native_cx(), wake_raw)
            .map_err(|t| throw_to_driver_error(runtime, "post", t))?;

        // Step 7: drain promise microtask job queue.
        let jobs_executed = drain_pending_jobs(runtime)?;

        if self.recording
            && let Some(tape) = &mut self.tape
        {
            tape.frames.push(TapeFrame {
                tick: input.tick,
                buttons: input.buttons,
                touches: input.touches,
                hits: input.hits,
                deliveries: recorded_deliveries,
                expected_checksum: self.shared.borrow().backend.scene_checksum(),
            });
        }

        Ok(TickOutcome {
            tick: input.tick,
            skipped_idle: false,
            flags,
            did_step,
            did_view,
            did_checkpoint,
            deliveries_processed,
            recovered_from_error,
            step_error,
            view_error,
            next_wake: self.next_wake,
            jobs_executed,
        })
    }

    /// Encodes the current linear model root to text via a borrowing call to
    /// `app.encode(root)` without handing out or saturating the live model.
    pub fn encode_model(&mut self, runtime: &mut Runtime) -> Result<String, DriverError> {
        if !self.mounted {
            return Err(DriverError::NotMounted);
        }
        let encode_h = self.fn_encode.ok_or(DriverError::MissingMethod("encode"))?;
        let encode_fn = runtime.held(encode_h);
        let root = runtime.linear_state();
        let raw = runtime
            .call_borrow(encode_fn, Value::UNDEFINED, root)
            .map_err(|t| throw_to_driver_error(runtime, "encode", t))?;
        if let Some(text) = runtime.string_lossy(raw) {
            return Ok(text);
        }
        runtime.scope(|scope| {
            let rooted = scope.root(raw);
            let s = scope
                .cx()
                .to_string(rooted.get())
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "encode", t))?;
            Ok(scope.cx().string_lossy(s).unwrap_or_default())
        })
    }

    /// Decodes `encoded` via `app.decode(encoded)` and installs a fresh unique
    /// clone as the runtime's linear state root (`set_linear_state_cloned`).
    pub fn reload_model(
        &mut self,
        runtime: &mut Runtime,
        encoded: &str,
    ) -> Result<(), DriverError> {
        if !self.mounted {
            return Err(DriverError::NotMounted);
        }
        self.decode_into_linear_root(runtime, encoded)
    }

    fn decode_into_linear_root(
        &mut self,
        runtime: &mut Runtime,
        encoded: &str,
    ) -> Result<(), DriverError> {
        let decode_h = self.fn_decode.ok_or(DriverError::MissingMethod("decode"))?;
        let app_h = self
            .shared
            .borrow()
            .app_handle
            .ok_or(DriverError::NotRegistered)?;
        runtime.scope(|scope| -> Result<(), DriverError> {
            let decode_fn = scope.cx().held(decode_h);
            let app_val = scope.cx().held(app_h);
            let text_val = scope.new_string(encoded)?;
            let decoded = scope
                .call(decode_fn, app_val, &[text_val.get()])
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "decode", t))?;
            scope.set_linear_state_cloned(decoded.get())?;
            Ok(())
        })
    }

    /// Runs a borrowing `app.view(root)` repaint on the current linear root.
    pub fn repaint(&mut self, runtime: &mut Runtime) -> Result<(), DriverError> {
        if !self.mounted {
            return Err(DriverError::NotMounted);
        }
        self.clear_view_error_screen();
        let view_fn = runtime.held(self.fn_view.expect("mounted"));
        let root = runtime.linear_state();
        runtime
            .call_borrow(view_fn, Value::UNDEFINED, root)
            .map_err(|t| throw_to_driver_error(runtime, "view", t))?;
        Ok(())
    }

    fn clear_view_error_screen(&mut self) {
        if let Some(id) = self.active_view_error_node.take() {
            let _ = self.shared.borrow_mut().backend.destroy_node(id);
        }
    }

    fn paint_view_error_screen(&mut self, msg: &str) {
        self.clear_view_error_screen();
        let mut st = self.shared.borrow_mut();
        let err_node = st.backend.create_node(NODE_VIEW);
        let _ = st.backend.insert_before(ROOT_NODE_ID, err_node, 0);
        let err_txt = st.backend.create_node(NODE_TEXT);
        let _ = st.backend.insert_before(err_node, err_txt, 0);
        let _ = st.backend.set_text(err_txt, &format!("Error: {msg}"));
        self.active_view_error_node = Some(err_node);
    }

    fn call_view_with_boundary(&mut self, runtime: &mut Runtime, app_val: Value) -> Option<String> {
        self.clear_view_error_screen();
        let view_fn = runtime.held(self.fn_view.expect("mounted"));
        let root = runtime.linear_state();
        let Err(v_throw) = runtime.call_borrow(view_fn, Value::UNDEFINED, root) else {
            return None;
        };
        if self.fn_q_len.is_none() {
            return Some(format_thrown_value(runtime, v_throw.0));
        }
        let msg = extract_view_error_message(runtime, v_throw.0);
        let has_cb = if let Some(cb_h) = self.fn_on_view_err {
            let _ = runtime.scope(|scope| -> Result<(), DriverError> {
                let cb_fn = scope.cx().held(cb_h);
                let msg_v = scope.new_string(&msg)?;
                let _ = scope.call(cb_fn, app_val, &[msg_v.get(), Value::TRUE]);
                Ok(())
            });
            true
        } else {
            false
        };
        if !has_cb && is_pui_error_code(&msg) {
            return Some(format_thrown_value(runtime, v_throw.0));
        }
        self.paint_view_error_screen(&msg);
        None
    }

    /// Replays every frame of `tape` against this mounted driver, verifying
    /// `initial_checksum` (when recorded) and every frame's `expected_checksum`.
    pub fn replay_tape(
        &mut self,
        runtime: &mut Runtime,
        tape: &Tape,
    ) -> Result<Vec<u64>, DriverError> {
        self.replay_tape_frames(runtime, tape, tape.frames.len())
    }

    /// Replays up to `max_frames` frames of `tape` (for time-travel inspection
    /// and `qjsc ui replay --until <frame>`), verifying checksums along the way.
    pub fn replay_tape_frames(
        &mut self,
        runtime: &mut Runtime,
        tape: &Tape,
        max_frames: usize,
    ) -> Result<Vec<u64>, DriverError> {
        if !self.mounted {
            return Err(DriverError::NotMounted);
        }
        if let Some(expected_mount) = tape.initial_checksum {
            let actual_mount = self.scene_checksum();
            if actual_mount != expected_mount {
                return Err(DriverError::ChecksumMismatch {
                    frame_index: None,
                    tick: 0,
                    expected: expected_mount,
                    actual: actual_mount,
                });
            }
        }
        let limit = max_frames.min(tape.frames.len());
        let mut checksums = Vec::with_capacity(limit);
        for (idx, frame) in tape.frames[..limit].iter().enumerate() {
            for del in &frame.deliveries {
                self.queue_delivery(del.request_id, del.ok, del.value.clone());
            }
            let _ = self.tick(
                runtime,
                TickInput {
                    tick: frame.tick,
                    buttons: frame.buttons,
                    touches: frame.touches.clone(),
                    hits: frame.hits.clone(),
                },
            )?;
            let actual = self.scene_checksum();
            if actual != frame.expected_checksum {
                return Err(DriverError::ChecksumMismatch {
                    frame_index: Some(idx),
                    tick: frame.tick,
                    expected: frame.expected_checksum,
                    actual,
                });
            }
            checksums.push(actual);
        }
        Ok(checksums)
    }

    /// Drains the current frame's DevTools `frameCost` and `messages` JSON snapshot
    /// (`app.__pui_devtoolsSnapshot()`) when available.
    pub fn devtools_snapshot(
        &mut self,
        runtime: &mut Runtime,
    ) -> Result<Option<String>, DriverError> {
        if !self.mounted {
            return Err(DriverError::NotMounted);
        }
        let Some(dt_h) = self.fn_devtools else {
            return Ok(None);
        };
        let app_h = self
            .shared
            .borrow()
            .app_handle
            .ok_or(DriverError::NotRegistered)?;
        runtime.scope(|scope| {
            let dt_fn = scope.cx().held(dt_h);
            let app_val = scope.cx().held(app_h);
            let raw = scope
                .call(dt_fn, app_val, &[])
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "devtools", t))?;
            let s = scope
                .cx()
                .to_string(raw.get())
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "devtools", t))?;
            Ok(Some(scope.cx().string_lossy(s).unwrap_or_default()))
        })
    }

    /// Releases all runtime handles and linear root state owned by this driver.
    pub fn teardown(&mut self, runtime: &mut Runtime) {
        for slot in [
            &mut self.ui_handle,
            &mut self.ports_handle,
            &mut self.fn_init,
            &mut self.fn_pre,
            &mut self.fn_step,
            &mut self.fn_view,
            &mut self.fn_checkpoint,
            &mut self.fn_post,
            &mut self.fn_recover,
            &mut self.fn_deliver,
            &mut self.fn_encode,
            &mut self.fn_decode,
            &mut self.fn_migrate,
            &mut self.fn_snapshot_workspaces,
            &mut self.fn_restore_workspaces,
            &mut self.fn_devtools,
            &mut self.fn_q_len,
            &mut self.fn_on_view_err,
        ] {
            if let Some(h) = slot.take() {
                runtime.release(h);
            }
        }
        self.active_view_error_node = None;
        if let Some(app_h) = self.shared.borrow_mut().app_handle.take() {
            runtime.release(app_h);
        }
        for cached in &mut self.touch_cache {
            if let Some(entry) = cached.take() {
                runtime.release(entry.touches_view);
                runtime.release(entry.hits_view);
            }
        }
        runtime.clear_linear_state();
        self.mounted = false;
        self.installed = false;
    }

    fn prepare_cached_touch_arrays(
        &mut self,
        runtime: &mut Runtime,
        touches: &[u32],
        hits: &[i32],
    ) -> Result<(Value, Value), DriverError> {
        let arity = touches.len();
        debug_assert!((1..=MAX_CACHED_TOUCH_ARITY).contains(&arity));
        let byte_len = arity * 4;
        let idx = arity - 1;

        let needs_alloc = match self.touch_cache[idx] {
            None => true,
            Some(entry) => {
                runtime.array_buffer_len(entry.touches_buf) != Some(byte_len)
                    || runtime.array_buffer_len(entry.hits_buf) != Some(byte_len)
            }
        };

        if needs_alloc {
            if let Some(old) = self.touch_cache[idx].take() {
                runtime.release(old.touches_view);
                runtime.release(old.hits_view);
            }
            let entry = runtime.scope(|scope| -> Result<CachedTouchArrays, DriverError> {
                let t_obj = create_typed_array_in_cx(scope.cx(), ElementKind::Uint32, arity)
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "touches_alloc", t))?;
                let t_root = scope.root_object(t_obj);
                let h_obj = create_typed_array_in_cx(scope.cx(), ElementKind::Int32, arity)
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "hits_alloc", t))?;
                let h_root = scope.root_object(h_obj);
                let (_, t_buf, _, _) = scope
                    .cx()
                    .typed_array_view(t_root.get())
                    .expect("fresh Uint32Array");
                let (_, h_buf, _, _) = scope
                    .cx()
                    .typed_array_view(h_root.get())
                    .expect("fresh Int32Array");
                Ok(CachedTouchArrays {
                    touches_view: scope.hold(t_root.as_value().get()),
                    touches_buf: t_buf,
                    hits_view: scope.hold(h_root.as_value().get()),
                    hits_buf: h_buf,
                })
            })?;
            self.touch_cache[idx] = Some(entry);
        }

        let entry = self.touch_cache[idx].expect("allocated above");
        let mut raw_t = [0u8; MAX_CACHED_TOUCH_ARITY * 4];
        let mut raw_h = [0u8; MAX_CACHED_TOUCH_ARITY * 4];
        for (i, &word) in touches.iter().enumerate() {
            raw_t[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
            let hit = hits.get(i).copied().unwrap_or(0);
            raw_h[i * 4..(i + 1) * 4].copy_from_slice(&hit.to_le_bytes());
        }
        {
            let mut cx = runtime.native_cx();
            cx.array_buffer_write(entry.touches_buf, 0, &raw_t[..byte_len])
                .map_err(|t| throw_to_driver_error_cx(&mut cx, "touches_write", t))?;
            cx.array_buffer_write(entry.hits_buf, 0, &raw_h[..byte_len])
                .map_err(|t| throw_to_driver_error_cx(&mut cx, "hits_write", t))?;
        }
        Ok((
            runtime.held(entry.touches_view),
            runtime.held(entry.hits_view),
        ))
    }
}

// ---------------------------------------------------------------------------
// Internal NativeCx / Value conversion helpers
// ---------------------------------------------------------------------------

fn bind_ui_fn(
    scope: &mut crate::embed::RootScope<'_, '_, '_>,
    target: ObjectId,
    name: &str,
    length: u32,
    body: impl Fn(&mut NativeCx<'_>, NativeCall) -> Result<Value, Throw> + 'static,
) -> Result<(), DriverError> {
    let func = if name == "__pui_mount" || name == "setTextRetaining" {
        scope
            .cx()
            .new_host_function(name, length, false, &[], Rc::new(body))?
    } else {
        scope
            .cx()
            .new_host_function_non_retaining(name, length, &[], Rc::new(body))?
    };
    let rooted = scope.root_object(func);
    scope
        .set_str(target, name, rooted.as_value().get())
        .map_err(|t| throw_to_driver_error_cx(scope.cx(), "install", t))?;
    Ok(())
}

fn extract_required_method(
    scope: &mut crate::embed::RootScope<'_, '_, '_>,
    app_obj: ObjectId,
    name: &'static str,
) -> Result<Handle, DriverError> {
    let val = scope
        .get_str(app_obj, name)
        .map_err(|t| throw_to_driver_error_cx(scope.cx(), name, t))?;
    if !scope.cx().is_callable(val.get()) {
        return Err(DriverError::MissingMethod(name));
    }
    Ok(scope.hold(val.get()))
}

fn extract_optional_method(
    scope: &mut crate::embed::RootScope<'_, '_, '_>,
    app_obj: ObjectId,
    name: &'static str,
) -> Result<Option<Handle>, DriverError> {
    let val = scope
        .get_str(app_obj, name)
        .map_err(|t| throw_to_driver_error_cx(scope.cx(), name, t))?;
    if val.get().is_undefined() || val.get().is_null() {
        return Ok(None);
    }
    if !scope.cx().is_callable(val.get()) {
        return Err(DriverError::InvalidMethod(name));
    }
    Ok(Some(scope.hold(val.get())))
}

#[inline]
fn u32_to_js_val(v: u32) -> Value {
    i32::try_from(v).map_or_else(|_| Value::number(f64::from(v)), Value::int32)
}

#[inline]
fn arg_to_f64_leaf(cx: &mut NativeCx<'_>, call: NativeCall, idx: usize) -> Result<f64, Throw> {
    let arg = call.arg(cx, idx);
    if let Some(i) = arg.as_int32() {
        return Ok(f64::from(i));
    }
    if arg.is_any_object() || arg.as_symbol().is_some() {
        return Err(type_err_throw(
            cx,
            "UI host operation expects a primitive numeric argument",
        ));
    }
    cx.to_number(arg)
}

#[inline]
fn arg_to_i32(cx: &mut NativeCx<'_>, call: NativeCall, idx: usize) -> Result<i32, Throw> {
    let arg = call.arg(cx, idx);
    if let Some(i) = arg.as_int32() {
        return Ok(i);
    }
    let num = arg_to_f64_leaf(cx, call, idx)?;
    Ok(crate::vm::number::to_int32(num))
}

#[inline]
fn arg_to_u32(cx: &mut NativeCx<'_>, call: NativeCall, idx: usize) -> Result<u32, Throw> {
    let arg = call.arg(cx, idx);
    if let Some(i) = arg.as_int32()
        && i >= 0
    {
        return Ok(i as u32);
    }
    let num = arg_to_f64_leaf(cx, call, idx)?;
    Ok(crate::vm::number::to_uint32(num))
}

#[inline]
fn arg_to_f64(cx: &mut NativeCx<'_>, call: NativeCall, idx: usize) -> Result<f64, Throw> {
    arg_to_f64_leaf(cx, call, idx)
}

fn arg_to_rust_string(
    cx: &mut NativeCx<'_>,
    call: NativeCall,
    idx: usize,
) -> Result<String, Throw> {
    let arg = call.arg(cx, idx);
    if let Some(s) = cx.string_lossy(arg) {
        return Ok(s);
    }
    if arg.is_any_object() || arg.as_symbol().is_some() {
        return Err(type_err_throw(
            cx,
            "UI host operation expects a primitive string argument",
        ));
    }
    let str_val = cx.to_string(arg)?;
    Ok(cx.string_lossy(str_val).unwrap_or_default())
}

fn value_to_u32_flags(runtime: &mut Runtime, val: Value) -> Result<u32, DriverError> {
    if let Some(i) = val.as_int32() {
        return Ok(i as u32);
    }
    let num = runtime.scope(|scope| {
        let rooted = scope.root(val);
        scope
            .cx()
            .to_number(rooted.get())
            .map_err(|t| throw_to_driver_error_cx(scope.cx(), "pre", t))
    })?;
    Ok(crate::vm::number::to_uint32(num))
}

fn value_to_wake_i64(cx: &mut NativeCx<'_>, val: Value) -> Result<i64, Throw> {
    if let Some(i) = val.as_int32() {
        return Ok(i64::from(i));
    }
    if val.is_undefined() || val.is_null() {
        return Ok(-1);
    }
    let num = cx.scope(|scope| {
        let rooted = scope.root(val);
        scope.cx().to_number(rooted.get())
    })?;
    if !num.is_finite() || num < 0.0 {
        Ok(-1)
    } else {
        Ok(num as i64)
    }
}

fn materialize_delivery_value(
    scope: &mut crate::embed::RootScope<'_, '_, '_>,
    val: &DeliveryValue,
) -> Result<Value, DriverError> {
    match val {
        DeliveryValue::Undefined => Ok(Value::UNDEFINED),
        DeliveryValue::Null => Ok(Value::NULL),
        DeliveryValue::Bool(b) => Ok(Value::bool(*b)),
        DeliveryValue::Int(i) => Ok(Value::int32(*i)),
        DeliveryValue::Float(f) => Ok(Value::number(*f)),
        DeliveryValue::String(s) => Ok(scope.new_string(s)?.get()),
        DeliveryValue::Bytes(bytes) => {
            let arr_obj = create_typed_array_in_cx(scope.cx(), ElementKind::Uint8, bytes.len())
                .map_err(|t| throw_to_driver_error_cx(scope.cx(), "deliver.bytes", t))?;
            let rooted = scope.root_object(arr_obj);
            let (_, buf_id, _, _) = scope
                .cx()
                .typed_array_view(rooted.get())
                .expect("fresh Uint8Array");
            if !bytes.is_empty() {
                scope
                    .cx()
                    .array_buffer_write(buf_id, 0, bytes)
                    .map_err(|t| throw_to_driver_error_cx(scope.cx(), "deliver.bytes", t))?;
            }
            Ok(rooted.as_value().get())
        }
    }
}

fn create_typed_array_in_cx(
    cx: &mut NativeCx<'_>,
    kind: ElementKind,
    length: usize,
) -> Result<ObjectId, Throw> {
    let ctor_intrinsic = match kind {
        ElementKind::Uint8 => Intrinsic::Uint8Array,
        ElementKind::Int32 => Intrinsic::Int32Array,
        ElementKind::Uint32 => Intrinsic::Uint32Array,
        _ => unreachable!("unsupported UI typed array element kind"),
    };
    let ctor = cx
        .ensure_intrinsic(ctor_intrinsic)
        .map_err(|e| heap_err_throw(cx, e))?;
    let ctor_val = Value::object(ctor);
    let len_val = i32::try_from(length).map_or_else(|_| Value::number(length as f64), Value::int32);
    let val = cx.construct(ctor_val, &[len_val], ctor_val)?;
    val.as_object()
        .ok_or_else(|| type_err_throw(cx, "TypedArray constructor did not return an object"))
}

fn allocate_ephemeral_touch_arrays(
    cx: &mut NativeCx<'_>,
    touches: &[u32],
    hits: &[i32],
) -> Result<(ObjectId, ObjectId), Throw> {
    let arity = touches.len();
    cx.scope(|scope| {
        let t_obj = create_typed_array_in_cx(scope.cx(), ElementKind::Uint32, arity)?;
        let t_root = scope.root_object(t_obj);
        let h_obj = create_typed_array_in_cx(scope.cx(), ElementKind::Int32, arity)?;
        let h_root = scope.root_object(h_obj);
        let (_, t_buf, _, _) = scope
            .cx()
            .typed_array_view(t_root.get())
            .expect("fresh Uint32Array");
        let (_, h_buf, _, _) = scope
            .cx()
            .typed_array_view(h_root.get())
            .expect("fresh Int32Array");
        let mut raw_t = Vec::with_capacity(arity * 4);
        let mut raw_h = Vec::with_capacity(arity * 4);
        for (i, &w) in touches.iter().enumerate() {
            raw_t.extend_from_slice(&w.to_le_bytes());
            let h = hits.get(i).copied().unwrap_or(0);
            raw_h.extend_from_slice(&h.to_le_bytes());
        }
        scope.cx().array_buffer_write(t_buf, 0, &raw_t)?;
        scope.cx().array_buffer_write(h_buf, 0, &raw_h)?;
        Ok((t_root.get(), h_root.get()))
    })
}

fn drain_pending_jobs(runtime: &mut Runtime) -> Result<u32, DriverError> {
    let mut count = 0u32;
    loop {
        match runtime.run_pending_job() {
            Ok(true) => count += 1,
            Ok(false) => return Ok(count),
            Err(throw) => return Err(throw_to_driver_error(runtime, "jobs", throw)),
        }
    }
}

fn host_err_throw(cx: &mut NativeCx<'_>, err: UiHostError) -> Throw {
    let msg = err.to_string();
    match cx.new_error(ErrorKind::Error, &msg) {
        Ok(val) => Throw(val),
        Err(herr) => heap_err_throw(cx, herr),
    }
}

fn type_err_throw(cx: &mut NativeCx<'_>, msg: &str) -> Throw {
    match cx.new_error(ErrorKind::Type, msg) {
        Ok(val) => Throw(val),
        Err(herr) => heap_err_throw(cx, herr),
    }
}

fn range_err_throw(cx: &mut NativeCx<'_>, msg: &str) -> Throw {
    match cx.new_error(ErrorKind::Range, msg) {
        Ok(val) => Throw(val),
        Err(herr) => heap_err_throw(cx, herr),
    }
}

fn heap_err_throw(cx: &NativeCx<'_>, err: HeapError) -> Throw {
    let _ = err;
    Throw(Value::object(cx.intrinsic(Intrinsic::OutOfMemoryError)))
}

fn is_pui_error_code(msg: &str) -> bool {
    let b = msg.as_bytes();
    b.len() >= 7
        && b[0] == b'P'
        && b[1] == b'U'
        && b[2] == b'I'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && b[5].is_ascii_digit()
        && b[6] == b':'
}

fn extract_view_error_message(runtime: &mut Runtime, thrown: Value) -> String {
    if let Some(s) = runtime.string_lossy(thrown) {
        return s;
    }
    if let Some(summary) = runtime.thrown_summary(thrown)
        && let Some(msg) = summary.message
    {
        return msg;
    }
    format_thrown_value(runtime, thrown)
}

fn extract_view_error_message_cx(cx: &mut NativeCx<'_>, thrown: Value) -> String {
    if let Some(s) = cx.string_lossy(thrown) {
        return s;
    }
    let found = cx.scope(|scope| {
        let rooted = scope.root(thrown);
        if let Some(obj) = rooted.get().as_object()
            && let Ok(msg_val) = scope.get_str(obj, "message")
        {
            return scope.cx().string_lossy(msg_val.get());
        }
        None
    });
    found.unwrap_or_else(|| format_thrown_value_cx(cx, thrown))
}

fn format_thrown_value(runtime: &mut Runtime, thrown: Value) -> String {
    if let Some(s) = runtime.string_lossy(thrown) {
        return s;
    }
    if let Some(summary) = runtime.thrown_summary(thrown) {
        match (summary.name, summary.message) {
            (Some(name), Some(msg)) if !msg.is_empty() => return format!("{name}: {msg}"),
            (Some(name), _) => return name,
            (None, Some(msg)) => return msg,
            (None, None) => {}
        }
    }
    runtime.scope(|scope| {
        let rooted = scope.root(thrown);
        match scope.cx().to_string(rooted.get()) {
            Ok(s) => scope
                .cx()
                .string_lossy(s)
                .unwrap_or_else(|| String::from("<exception>")),
            Err(_) => String::from("<exception>"),
        }
    })
}

fn format_thrown_value_cx(cx: &mut NativeCx<'_>, thrown: Value) -> String {
    if let Some(s) = cx.string_lossy(thrown) {
        return s;
    }
    cx.scope(|scope| {
        let rooted = scope.root(thrown);
        if let Some(obj) = rooted.get().as_object()
            && let Ok(msg_val) = scope.get_str(obj, "message")
            && let Some(msg) = scope.cx().string_lossy(msg_val.get())
            && !msg.is_empty()
        {
            if let Ok(name_val) = scope.get_str(obj, "name")
                && let Some(name) = scope.cx().string_lossy(name_val.get())
                && !name.is_empty()
            {
                return format!("{name}: {msg}");
            }
            return msg;
        }
        match scope.cx().to_string(rooted.get()) {
            Ok(s) => scope
                .cx()
                .string_lossy(s)
                .unwrap_or_else(|| String::from("<exception>")),
            Err(_) => String::from("<exception>"),
        }
    })
}

fn throw_to_driver_error(runtime: &mut Runtime, phase: &'static str, throw: Throw) -> DriverError {
    DriverError::JsException {
        phase,
        message: format_thrown_value(runtime, throw.0),
    }
}

fn throw_to_driver_error_cx(
    cx: &mut NativeCx<'_>,
    phase: &'static str,
    throw: Throw,
) -> DriverError {
    DriverError::JsException {
        phase,
        message: format_thrown_value_cx(cx, throw.0),
    }
}

// ---------------------------------------------------------------------------
// Core unit tests (no front-end compiler required)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_sample_scene(host: &mut impl UiBackend) -> (u32, u32, u32) {
        let header = host.create_node(NODE_VIEW);
        let title = host.create_node(NODE_TEXT);
        let icon = host.create_node(NODE_IMAGE);
        host.insert_before(ROOT_NODE_ID, header, 0).unwrap();
        host.insert_before(header, title, 0).unwrap();
        host.insert_before(header, icon, title).unwrap(); // icon before title!

        let s_head = host.intern_style_class("p-4 flex bg-black");
        let s_head_perm = host.intern_style_class("bg-black   p-4 flex");
        assert_eq!(s_head, s_head_perm);

        host.set_style(header, s_head).unwrap();
        host.set_prop(header, 7, 0.5).unwrap();
        host.set_prop(header, 2, -0.0).unwrap();
        host.set_text(title, "Perceus-UI").unwrap();
        host.set_image(icon, 42).unwrap();
        host.set_focus(header).unwrap();
        host.set_active(icon, true).unwrap();
        (header, title, icon)
    }

    #[test]
    fn tree_and_flat_hosts_produce_identical_checksums_and_bounds() {
        let mut tree = TreeUiHost::new();
        let mut flat = FlatBufferUiHost::new();

        let (h1, t1, i1) = apply_sample_scene(&mut tree);
        let (h2, t2, i2) = apply_sample_scene(&mut flat);
        assert_eq!((h1, t1, i1), (h2, t2, i2));
        assert_eq!(tree.host_op_count(), flat.host_op_count());
        assert_eq!(tree.scene_checksum(), flat.scene_checksum());

        // Check `-0.0` vs `+0.0` canonicalization in props.
        flat.set_prop(h2, 2, 0.0).unwrap();
        assert_eq!(tree.scene_checksum(), flat.scene_checksum());

        // Check default layout bounds & hit-testing parity.
        assert_eq!(tree.get_node_bounds(t1), flat.get_node_bounds(t2));
        assert_eq!(tree.get_node_bounds(i1), flat.get_node_bounds(i2));
        let (tx, ty, tw, th) = tree.get_node_bounds(t1).unwrap();
        assert_eq!(tree.hit_test(tx + tw / 2, ty + th / 2), t1);
        assert_eq!(flat.hit_test(tx + tw / 2, ty + th / 2), t2);
        assert_eq!(tree.hit_test(-10, -10), 0);
        assert_eq!(flat.hit_test(-10, -10), 0);
    }

    #[test]
    fn strict_validation_cycles_stale_handles_and_keep_alive() {
        let mut tree = TreeUiHost::new();
        let mut flat = FlatBufferUiHost::new();

        for host in [
            &mut tree as &mut dyn UiBackend,
            &mut flat as &mut dyn UiBackend,
        ] {
            assert_eq!(
                host.destroy_node(ROOT_NODE_ID),
                Err(UiHostError::CannotMutateRoot)
            );
            assert_eq!(host.destroy_node(999), Err(UiHostError::InvalidNode(999)));

            let a = host.create_node(NODE_VIEW);
            let b = host.create_node(NODE_VIEW);
            let txt = host.create_node(NODE_TEXT);
            host.set_text(txt, "kept alive").unwrap();
            host.insert_before(ROOT_NODE_ID, a, 0).unwrap();
            host.insert_before(a, b, 0).unwrap();
            host.insert_before(b, txt, 0).unwrap();

            // Cycle prevention: `a` cannot be inserted under its descendant `b`.
            assert_eq!(
                host.insert_before(b, a, 0),
                Err(UiHostError::CycleDetected {
                    parent: b,
                    child: a,
                })
            );

            let mounted_cs = host.scene_checksum();
            // Detach `a` (`keepAlive`), verify checksum changes, then re-attach
            // `a` and verify the entire subtree + checksum are preserved!
            host.remove_child(ROOT_NODE_ID, a).unwrap();
            assert_ne!(host.scene_checksum(), mounted_cs);
            host.insert_before(ROOT_NODE_ID, a, 0).unwrap();
            assert_eq!(host.scene_checksum(), mounted_cs);

            // Destroy `a` (which also destroys `b` and `txt`); old handle `b`
            // must be rejected even after a new node reuses the freed slot!
            host.destroy_node(a).unwrap();
            let reused = host.create_node(NODE_VIEW);
            assert_ne!(reused, txt);
            assert_eq!(host.set_style(txt, 1), Err(UiHostError::InvalidNode(txt)));
            assert_eq!(host.set_style(b, 1), Err(UiHostError::InvalidNode(b)));
        }
        assert_eq!(tree.scene_checksum(), flat.scene_checksum());
    }

    #[test]
    fn flat_buffer_host_does_zero_reallocations_in_steady_state() {
        let mut flat = FlatBufferUiHost::with_capacity(64, 1024);
        let row = flat.create_node(NODE_VIEW);
        let label = flat.create_node(NODE_TEXT);
        flat.insert_before(ROOT_NODE_ID, row, 0).unwrap();
        flat.insert_before(row, label, 0).unwrap();
        flat.set_text(label, "count: 0").unwrap();
        flat.set_prop(row, 1, 0.0).unwrap();

        let fp_before = flat.buffer_allocation_fingerprint();
        for i in 1..=2_000 {
            flat.set_style(row, i % 7).unwrap();
            flat.set_prop(row, 1, f64::from(i)).unwrap();
            flat.set_prop(row, 2, f64::from(i * 2)).unwrap();
            flat.set_text(label, "count: 12345").unwrap();
            let tmp = flat.create_node(NODE_VIEW);
            flat.insert_before(row, tmp, 0).unwrap();
            flat.destroy_node(tmp).unwrap();
            let _ = flat.scene_checksum();
        }
        assert_eq!(flat.buffer_allocation_fingerprint(), fp_before);
    }

    #[test]
    fn tape_roundtrip_preserves_all_fields_bit_for_bit() {
        let mut tape = Tape::new((466, 466), 60, "schema:\"v1\"\nline2");
        tape.initial_checksum = Some(0x1234_5678_9abc_def0);
        tape.frames.push(TapeFrame {
            tick: 0,
            buttons: 0x03,
            touches: vec![TouchContact::down(1, 120, 240).pack()],
            hits: vec![5],
            deliveries: vec![
                TapeDelivery {
                    request_id: 1,
                    ok: true,
                    value: DeliveryValue::String(String::from("hello\n\"world\"\\ok")),
                },
                TapeDelivery {
                    request_id: 2,
                    ok: false,
                    value: DeliveryValue::Float(-0.0),
                },
                TapeDelivery {
                    request_id: 3,
                    ok: true,
                    value: DeliveryValue::Bytes(vec![0x00, 0xde, 0xad, 0xff]),
                },
            ],
            expected_checksum: 0xfedc_ba98_7654_3210,
        });
        let text = tape.encode();
        let decoded = Tape::decode(&text).unwrap();
        assert_eq!(decoded, tape);
        if let DeliveryValue::Float(f) = decoded.frames[0].deliveries[1].value {
            assert_eq!(f.to_bits(), (-0.0f64).to_bits());
        } else {
            panic!("expected float");
        }
    }
}
