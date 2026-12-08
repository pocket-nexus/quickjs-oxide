//! PocketJS / Perceus-UI cross-language style constants, palette, font slots,
//! and core `StyleRecord` / `AnimTimeline` data structures.
//!
//! Mirrors PocketJS `contracts/spec/spec.ts` and `framework/compiler/tailwind.ts`
//! byte-for-byte.

use std::collections::BTreeMap;

/// Logical screen width in pixels (PocketJS default).
pub const SCREEN_W: u32 = 480;
/// Logical screen height in pixels (PocketJS default).
pub const SCREEN_H: u32 = 272;

/// Sentinel style id clearing a node back to its default style.
pub const STYLE_ID_NONE: i32 = -1;

/// `f32` sentinel for `w-full` / `h-full` (`prop::WIDTH` / `prop::HEIGHT`): 100% of parent.
pub const SIZE_FULL: f32 = -1.0;

/// Maximum baked font-atlas slots (`0..64`).
pub const MAX_FONT_SLOTS: usize = 64;

/// Transition mask meaning every animatable property (`transition-all`).
pub const TRANSITION_MASK_ALL: u32 = 0xffff_ffff;

/// Maximum compile-time combinations allowed for a conditional `class` attribute (`PUI502`).
pub const MAX_CONDITIONAL_COMBINATIONS: usize = 256;

/// `DCST` binary style table constants (`spec.ts`).
pub const STYLE_MAGIC: u32 = 0x5453_4344; // "DCST" LE
pub const STYLE_VERSION: u16 = 2;
pub const STYLE_HEADER_SIZE: usize = 12;
pub const STYLE_TRANSITION_SIZE: usize = 12;
pub const STYLE_PROP_RECORD_SIZE: usize = 6;

pub const STYLE_VARIANT_BASE: u8 = 1 << 0;
pub const STYLE_VARIANT_FOCUS: u8 = 1 << 1;
pub const STYLE_VARIANT_ACTIVE: u8 = 1 << 2;
pub const STYLE_HAS_TRANSITION: u8 = 1 << 3;
pub const STYLE_HAS_ANIMATION: u8 = 1 << 4;
pub const STYLE_VARIANT_HOVER: u8 = 1 << 5;

pub const ANIM_ENTRY_HEADER_SIZE: usize = 8;
pub const ANIM_SEGMENT_SIZE: usize = 14;
pub const ANIM_BEZIER_EXTRA_SIZE: usize = 16;
pub const ANIM_FILL_BACKWARDS: u8 = 1 << 0;
pub const ANIM_FILL_FORWARDS: u8 = 1 << 1;

/// Property IDs (`u8`, stable, append-only; 0 is reserved).
///
/// Groups:
/// - `1..=63`: layout
/// - `64..=95`: visual
/// - `96..=127`: text
/// - `128..=159`: transform & arc
pub mod prop {
    // -- layout (1..63) --
    pub const WIDTH: u8 = 1;
    pub const HEIGHT: u8 = 2;
    pub const MIN_W: u8 = 3;
    pub const MIN_H: u8 = 4;
    pub const MAX_W: u8 = 5;
    pub const MAX_H: u8 = 6;
    pub const PADDING_T: u8 = 8;
    pub const PADDING_R: u8 = 9;
    pub const PADDING_B: u8 = 10;
    pub const PADDING_L: u8 = 11;
    pub const MARGIN_T: u8 = 12;
    pub const MARGIN_R: u8 = 13;
    pub const MARGIN_B: u8 = 14;
    pub const MARGIN_L: u8 = 15;
    pub const GAP: u8 = 16;
    pub const FLEX_DIR: u8 = 17;
    pub const JUSTIFY: u8 = 18;
    pub const ALIGN: u8 = 19;
    pub const GROW: u8 = 20;
    pub const SHRINK: u8 = 21;
    pub const BASIS: u8 = 22;
    pub const FLEX_WRAP: u8 = 23;
    pub const POS_TYPE: u8 = 24;
    pub const INSET_T: u8 = 25;
    pub const INSET_R: u8 = 26;
    pub const INSET_B: u8 = 27;
    pub const INSET_L: u8 = 28;
    pub const DISPLAY: u8 = 29;
    pub const OVERFLOW: u8 = 30;
    pub const Z_INDEX: u8 = 31;
    pub const HIT_PASS: u8 = 32;
    pub const CONTAIN: u8 = 33;

    // -- visual (64..95) --
    pub const BG_COLOR: u8 = 64;
    pub const GRAD_FROM: u8 = 65;
    pub const GRAD_TO: u8 = 66;
    pub const GRAD_DIR: u8 = 67;
    pub const RADIUS: u8 = 68;
    pub const OPACITY: u8 = 69;
    pub const BORDER_COLOR: u8 = 70;
    pub const BORDER_WIDTH: u8 = 71;
    pub const SHADOW: u8 = 72;
    pub const BEVEL_OUTER_LIGHT: u8 = 77;
    pub const BEVEL_OUTER_DARK: u8 = 78;
    pub const BEVEL_INNER_LIGHT: u8 = 79;
    pub const BEVEL_INNER_DARK: u8 = 80;
    pub const BEVEL_WIDTH: u8 = 81;
    pub const GRAD_VIA: u8 = 82;
    pub const GRAD_VIA_POS: u8 = 83;
    pub const CURSOR: u8 = 84;

    // -- text (96..127) --
    pub const TEXT_COLOR: u8 = 96;
    pub const FONT_SLOT: u8 = 97;
    pub const TEXT_ALIGN: u8 = 98;
    pub const LINE_HEIGHT: u8 = 99;
    pub const TRACKING: u8 = 100;
    pub const TEXT_WRAP: u8 = 101;

    // -- transform & arc (128..159) --
    pub const TRANSLATE_X: u8 = 128;
    pub const TRANSLATE_Y: u8 = 129;
    pub const SCALE: u8 = 130;
    pub const ROTATE: u8 = 131;
    pub const SCALE_X: u8 = 132;
    pub const SCALE_Y: u8 = 133;
    pub const ORIGIN_X: u8 = 134;
    pub const ORIGIN_Y: u8 = 135;
    pub const ROTATE_X: u8 = 136;
    pub const ROTATE_Y: u8 = 137;
    pub const TRANSLATE_Z: u8 = 138;
    pub const PERSPECTIVE: u8 = 139;
    pub const ARC_START: u8 = 140;
    pub const ARC_SWEEP: u8 = 141;
    pub const ARC_WIDTH: u8 = 142;
    pub const SKEW_X: u8 = 143;
}

/// Property payload encoding kind (`spec.ts` `VALUE_KIND`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    /// IEEE-754 `f32` bits (dimensions, scalars, degrees).
    F32 = 0,
    /// Packed `u32` ABGR color (`0xAABBGGRR`).
    Color = 1,
    /// Plain integer / enum ordinal stored as `u32`.
    Int = 2,
}

/// Wire enum ordinals (`spec.ts` `ENUMS`).
pub mod enums {
    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum FlexDir {
        Row = 0,
        Col = 1,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Cursor {
        Inherit = 0,
        Default = 1,
        Pointer = 2,
        Text = 3,
        NotAllowed = 4,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Justify {
        Start = 0,
        Center = 1,
        End = 2,
        Between = 3,
        Around = 4,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Align {
        Start = 0,
        Center = 1,
        End = 2,
        Stretch = 3,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum PosType {
        Relative = 0,
        Absolute = 1,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Display {
        Flex = 0,
        None = 1,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Overflow {
        Visible = 0,
        Hidden = 1,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Contain {
        None = 0,
        Strict = 1,
        Baked = 2,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum TextAlign {
        Left = 0,
        Center = 1,
        Right = 2,
    }

    #[repr(u8)]
    #[allow(clippy::enum_variant_names)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum GradDir {
        ToTop = 0,
        ToBottom = 1,
        ToLeft = 2,
        ToRight = 3,
    }

    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Easing {
        Linear = 0,
        EaseIn = 1,
        EaseOut = 2,
        EaseInOut = 3,
        OutBack = 4,
        Spring = 5,
        SpringBouncy = 6,
        CubicBezier = 7,
    }
}

pub use enums::{
    Align, Contain, Cursor, Display, Easing, FlexDir, GradDir, Justify, Overflow, PosType,
    TextAlign,
};

const PROP_METADATA: &[(u8, &str, ValueKind, bool)] = &[
    (prop::WIDTH, "width", ValueKind::F32, true),
    (prop::HEIGHT, "height", ValueKind::F32, true),
    (prop::MIN_W, "minW", ValueKind::F32, true),
    (prop::MIN_H, "minH", ValueKind::F32, true),
    (prop::MAX_W, "maxW", ValueKind::F32, true),
    (prop::MAX_H, "maxH", ValueKind::F32, true),
    (prop::PADDING_T, "paddingT", ValueKind::F32, true),
    (prop::PADDING_R, "paddingR", ValueKind::F32, true),
    (prop::PADDING_B, "paddingB", ValueKind::F32, true),
    (prop::PADDING_L, "paddingL", ValueKind::F32, true),
    (prop::MARGIN_T, "marginT", ValueKind::F32, true),
    (prop::MARGIN_R, "marginR", ValueKind::F32, true),
    (prop::MARGIN_B, "marginB", ValueKind::F32, true),
    (prop::MARGIN_L, "marginL", ValueKind::F32, true),
    (prop::GAP, "gap", ValueKind::F32, true),
    (prop::FLEX_DIR, "flexDir", ValueKind::Int, true),
    (prop::JUSTIFY, "justify", ValueKind::Int, true),
    (prop::ALIGN, "align", ValueKind::Int, true),
    (prop::GROW, "grow", ValueKind::F32, true),
    (prop::SHRINK, "shrink", ValueKind::F32, true),
    (prop::BASIS, "basis", ValueKind::F32, true),
    (prop::FLEX_WRAP, "flexWrap", ValueKind::Int, true),
    (prop::POS_TYPE, "posType", ValueKind::Int, true),
    (prop::INSET_T, "insetT", ValueKind::F32, true),
    (prop::INSET_R, "insetR", ValueKind::F32, true),
    (prop::INSET_B, "insetB", ValueKind::F32, true),
    (prop::INSET_L, "insetL", ValueKind::F32, true),
    (prop::DISPLAY, "display", ValueKind::Int, true),
    (prop::OVERFLOW, "overflow", ValueKind::Int, true),
    (prop::Z_INDEX, "zIndex", ValueKind::Int, false),
    (prop::HIT_PASS, "hitPass", ValueKind::Int, false),
    (prop::CONTAIN, "contain", ValueKind::Int, true),
    (prop::BG_COLOR, "bgColor", ValueKind::Color, false),
    (prop::GRAD_FROM, "gradFrom", ValueKind::Color, false),
    (prop::GRAD_TO, "gradTo", ValueKind::Color, false),
    (prop::GRAD_DIR, "gradDir", ValueKind::Int, false),
    (prop::RADIUS, "radius", ValueKind::F32, false),
    (prop::OPACITY, "opacity", ValueKind::F32, false),
    (prop::BORDER_COLOR, "borderColor", ValueKind::Color, false),
    (prop::BORDER_WIDTH, "borderWidth", ValueKind::F32, false),
    (prop::SHADOW, "shadow", ValueKind::Int, false),
    (
        prop::BEVEL_OUTER_LIGHT,
        "bevelOuterLight",
        ValueKind::Color,
        false,
    ),
    (
        prop::BEVEL_OUTER_DARK,
        "bevelOuterDark",
        ValueKind::Color,
        false,
    ),
    (
        prop::BEVEL_INNER_LIGHT,
        "bevelInnerLight",
        ValueKind::Color,
        false,
    ),
    (
        prop::BEVEL_INNER_DARK,
        "bevelInnerDark",
        ValueKind::Color,
        false,
    ),
    (prop::BEVEL_WIDTH, "bevelWidth", ValueKind::F32, false),
    (prop::GRAD_VIA, "gradVia", ValueKind::Color, false),
    (prop::GRAD_VIA_POS, "gradViaPos", ValueKind::F32, false),
    (prop::CURSOR, "cursor", ValueKind::Int, false),
    (prop::TEXT_COLOR, "textColor", ValueKind::Color, false),
    (prop::FONT_SLOT, "fontSlot", ValueKind::Int, true),
    (prop::TEXT_ALIGN, "textAlign", ValueKind::Int, true),
    (prop::LINE_HEIGHT, "lineHeight", ValueKind::F32, true),
    (prop::TRACKING, "tracking", ValueKind::F32, true),
    (prop::TEXT_WRAP, "textWrap", ValueKind::Int, true),
    (prop::TRANSLATE_X, "translateX", ValueKind::F32, false),
    (prop::TRANSLATE_Y, "translateY", ValueKind::F32, false),
    (prop::SCALE, "scale", ValueKind::F32, false),
    (prop::ROTATE, "rotate", ValueKind::F32, false),
    (prop::SCALE_X, "scaleX", ValueKind::F32, false),
    (prop::SCALE_Y, "scaleY", ValueKind::F32, false),
    (prop::ORIGIN_X, "originX", ValueKind::F32, false),
    (prop::ORIGIN_Y, "originY", ValueKind::F32, false),
    (prop::ROTATE_X, "rotateX", ValueKind::F32, false),
    (prop::ROTATE_Y, "rotateY", ValueKind::F32, false),
    (prop::TRANSLATE_Z, "translateZ", ValueKind::F32, false),
    (prop::PERSPECTIVE, "perspective", ValueKind::F32, false),
    (prop::ARC_START, "arcStart", ValueKind::F32, false),
    (prop::ARC_SWEEP, "arcSweep", ValueKind::F32, false),
    (prop::ARC_WIDTH, "arcWidth", ValueKind::F32, false),
    (prop::SKEW_X, "skewX", ValueKind::F32, false),
];

/// Ordered list of animatable `PROP` IDs (`spec.ts` `ANIMATABLE`).
/// Index `0..32` corresponds to the bit index in `StyleTransition::mask`;
/// index `>= 32` is timeline/`animate()`-only.
pub const ANIMATABLE: [u8; 39] = [
    prop::WIDTH,        // 0
    prop::HEIGHT,       // 1
    prop::PADDING_T,    // 2
    prop::PADDING_R,    // 3
    prop::PADDING_B,    // 4
    prop::PADDING_L,    // 5
    prop::MARGIN_T,     // 6
    prop::MARGIN_R,     // 7
    prop::MARGIN_B,     // 8
    prop::MARGIN_L,     // 9
    prop::GAP,          // 10
    prop::BASIS,        // 11
    prop::INSET_T,      // 12
    prop::INSET_R,      // 13
    prop::INSET_B,      // 14
    prop::INSET_L,      // 15
    prop::BG_COLOR,     // 16
    prop::GRAD_FROM,    // 17
    prop::GRAD_TO,      // 18
    prop::RADIUS,       // 19
    prop::OPACITY,      // 20
    prop::BORDER_COLOR, // 21
    prop::BORDER_WIDTH, // 22
    prop::TEXT_COLOR,   // 23
    prop::LINE_HEIGHT,  // 24
    prop::TRACKING,     // 25
    prop::TRANSLATE_X,  // 26
    prop::TRANSLATE_Y,  // 27
    prop::SCALE,        // 28
    prop::ROTATE,       // 29
    prop::SCALE_X,      // 30
    prop::SCALE_Y,      // 31
    prop::ROTATE_X,     // 32
    prop::ROTATE_Y,     // 33
    prop::TRANSLATE_Z,  // 34
    prop::ARC_START,    // 35
    prop::ARC_SWEEP,    // 36
    prop::ARC_WIDTH,    // 37
    prop::SKEW_X,       // 38
];

/// Look up a `PROP` ID by its canonical JS name (e.g. `"translateX"` -> `Some(128)`).
pub fn prop_by_name(name: &str) -> Option<u8> {
    PROP_METADATA
        .iter()
        .find(|(_, prop_name, _, _)| *prop_name == name)
        .map(|(id, _, _, _)| *id)
}

/// Canonical JS property name for a `PROP` ID.
pub fn prop_name(prop_id: u8) -> Option<&'static str> {
    PROP_METADATA
        .iter()
        .find(|(id, _, _, _)| *id == prop_id)
        .map(|(_, name, _, _)| *name)
}

/// Value encoding kind for a `PROP` ID.
pub fn prop_value_kind(prop_id: u8) -> Option<ValueKind> {
    PROP_METADATA
        .iter()
        .find(|(id, _, _, _)| *id == prop_id)
        .map(|(_, _, kind, _)| *kind)
}

/// Whether changing `prop_id` invalidates layout.
pub fn is_layout_dirtying(prop_id: u8) -> bool {
    PROP_METADATA
        .iter()
        .find(|(id, _, _, _)| *id == prop_id)
        .is_some_and(|(_, _, _, dirty)| *dirty)
}

/// Animation bit index (`0..39`) for `prop_id`, or `None` if not animatable.
pub fn anim_bit(prop_id: u8) -> Option<u8> {
    ANIMATABLE
        .iter()
        .position(|&p| p == prop_id)
        .map(|idx| idx as u8)
}

/// Whether `prop_id` is animatable via timelines or transitions.
#[inline]
pub fn is_animatable(prop_id: u8) -> bool {
    anim_bit(prop_id).is_some()
}

/// Pack RGBA components as `u32` ABGR (`0xAABBGGRR`, PSP GE `COLOR_8888` layout).
#[inline]
pub const fn abgr(r: u8, g: u8, b: u8, a: u8) -> u32 {
    ((a as u32) << 24) | ((b as u32) << 16) | ((g as u32) << 8) | (r as u32)
}

/// IEEE-754 `f32` bits of `v` as `u32`.
#[inline]
pub const fn f32_bits(v: f32) -> u32 {
    v.to_bits()
}

/// Convert `f64` through IEEE-754 `f32` rounding (`Math.fround` / `DataView.setFloat32`) to `u32` bits.
#[inline]
pub(crate) fn f32_bits_f64(v: f64) -> u32 {
    (v as f32).to_bits()
}

/// `f32` value from its `u32` IEEE-754 bits.
#[inline]
pub const fn bits_f32(bits: u32) -> f32 {
    f32::from_bits(bits)
}

/// ECMAScript `Math.round` semantics (ties round toward `+infinity`).
#[inline]
pub(crate) fn js_math_round(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    if x > 0.0 {
        x.round()
    } else {
        let f = x.floor();
        if x - f >= 0.5 { f + 1.0 } else { f }
    }
}

// ---------------------------------------------------------------------------
// Font slots (tailwind.ts)
// ---------------------------------------------------------------------------

/// Legacy baked px sizes, index-aligned with slots `0..=6` (regular) and `7..=13` (bold).
pub const FONT_PX: [u32; 7] = [12, 14, 16, 18, 20, 24, 36];
/// Display `text-5xl` size (`54px`), slots 14 (regular) and 15 (bold).
pub const LARGE_FONT_PX: u32 = 54;
pub const LARGE_FONT_REGULAR_SLOT: u32 = 14;
pub const LARGE_FONT_BOLD_SLOT: u32 = 15;
/// Monospace sizes (`font-mono`), slots `16..=18` (regular weight only).
pub const MONO_FONT_PX: [u32; 3] = [12, 14, 16];
pub const MONO_SLOT_BASE: u32 = 16;
/// Small `text-2xs` size (`10px`), slots 19 (regular) and 20 (bold).
pub const SMALL_FONT_PX: u32 = 10;
pub const SMALL_FONT_REGULAR_SLOT: u32 = 19;
pub const SMALL_FONT_BOLD_SLOT: u32 = 20;
/// Default font slot when no size/weight utility applies (`16px` regular = slot `2`).
pub const DEFAULT_FONT_SLOT: u32 = 2;

/// Named Tailwind text size steps (`TEXT_SIZE_PX` in `tailwind.ts`).
pub const TEXT_SIZE_PX: &[(&str, u32)] = &[
    ("2xs", 10),
    ("xs", 12),
    ("sm", 14),
    ("base", 16),
    ("lg", 18),
    ("xl", 20),
    ("2xl", 24),
    ("4xl", 36),
    ("5xl", 54),
];

/// Look up pixel height for a Tailwind `text-<size>` suffix.
pub fn text_size_px(name: &str) -> Option<u32> {
    TEXT_SIZE_PX
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, px)| *px)
}

/// An application-bound font slot (`24..64`, `app.fonts.slots`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AppFontSlotBinding {
    pub slot: u32,
    pub px: u32,
    /// `"regular"`, `"bold"`, `"mono"`, or a custom face name from `ThemeConfig::font_faces`.
    pub face: String,
    pub line_height: Option<u32>,
}

impl AppFontSlotBinding {
    /// Validate that the slot lies in the application range `24..MAX_FONT_SLOTS`.
    pub fn validate(&self) -> Result<(), String> {
        if (24..MAX_FONT_SLOTS as u32).contains(&self.slot) {
            Ok(())
        } else {
            Err(format!(
                "app font slot {} is outside 24..{}",
                self.slot,
                MAX_FONT_SLOTS - 1
            ))
        }
    }
}

/// Resolved facts for one font slot index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontSlotInfo {
    pub px: u32,
    pub bold: bool,
    pub mono: bool,
    pub face: String,
    pub line_height: Option<u32>,
}

fn face_of(bold: bool, mono: bool, face: Option<&str>) -> &str {
    if mono {
        "mono"
    } else if let Some(f) = face {
        f
    } else if bold {
        "bold"
    } else {
        "regular"
    }
}

/// Resolve a `(px, bold, mono, face)` request to a font slot index (`0..64`).
/// Application bindings in `app_slots` take precedence over built-in ramp slots.
pub fn font_slot_for(
    px: u32,
    bold: bool,
    mono: bool,
    face: Option<&str>,
    app_slots: &[AppFontSlotBinding],
) -> Result<u32, String> {
    let kind = face_of(bold, mono, face);
    if let Some(bound) = app_slots.iter().find(|s| s.px == px && s.face == kind) {
        return Ok(bound.slot);
    }
    if let Some(named_face) = face {
        return Err(format!(
            "no font slot for {px}px {named_face}; bind one in theme fontSlots"
        ));
    }
    if mono {
        let Some(idx) = MONO_FONT_PX.iter().position(|&p| p == px) else {
            return Err(format!("no monospace font slot for {px}px"));
        };
        return Ok(MONO_SLOT_BASE + idx as u32);
    }
    if px == LARGE_FONT_PX {
        return Ok(if bold {
            LARGE_FONT_BOLD_SLOT
        } else {
            LARGE_FONT_REGULAR_SLOT
        });
    }
    if px == SMALL_FONT_PX {
        return Ok(if bold {
            SMALL_FONT_BOLD_SLOT
        } else {
            SMALL_FONT_REGULAR_SLOT
        });
    }
    let Some(idx) = FONT_PX.iter().position(|&p| p == px) else {
        let weight = if bold { " bold" } else { "" };
        return Err(format!(
            "no font slot for {px}px{weight}; bind one in theme fontSlots"
        ));
    };
    Ok(if bold { 7 + idx as u32 } else { idx as u32 })
}

/// Inverse of [`font_slot_for`]: return metrics/face info for `slot`.
pub fn font_slot_info(slot: u32, app_slots: &[AppFontSlotBinding]) -> Result<FontSlotInfo, String> {
    if let Some(bound) = app_slots.iter().find(|e| e.slot == slot) {
        return Ok(FontSlotInfo {
            px: bound.px,
            bold: bound.face == "bold",
            mono: bound.face == "mono",
            face: bound.face.clone(),
            line_height: bound.line_height,
        });
    }
    let builtin = |px: u32, bold: bool, mono: bool| FontSlotInfo {
        px,
        bold,
        mono,
        face: face_of(bold, mono, None).to_owned(),
        line_height: None,
    };
    if slot == SMALL_FONT_REGULAR_SLOT {
        return Ok(builtin(SMALL_FONT_PX, false, false));
    }
    if slot == SMALL_FONT_BOLD_SLOT {
        return Ok(builtin(SMALL_FONT_PX, true, false));
    }
    if slot >= MONO_SLOT_BASE {
        let idx = (slot - MONO_SLOT_BASE) as usize;
        let Some(&px) = MONO_FONT_PX.get(idx) else {
            return Err(format!("bad font slot {slot}"));
        };
        return Ok(builtin(px, false, true));
    }
    if slot == LARGE_FONT_REGULAR_SLOT {
        return Ok(builtin(LARGE_FONT_PX, false, false));
    }
    if slot == LARGE_FONT_BOLD_SLOT {
        return Ok(builtin(LARGE_FONT_PX, true, false));
    }
    let bold = slot >= 7;
    let idx = (if bold { slot - 7 } else { slot }) as usize;
    let Some(&px) = FONT_PX.get(idx) else {
        return Err(format!("bad font slot {slot}"));
    };
    Ok(builtin(px, bold, false))
}

// ---------------------------------------------------------------------------
// Palette & Color Parsing (tailwind.ts)
// ---------------------------------------------------------------------------

pub const SHADES: [u16; 11] = [50, 100, 200, 300, 400, 500, 600, 700, 800, 900, 950];

pub const PALETTE: &[(&str, [u32; 11])] = &[
    (
        "slate",
        [
            0xf8fafc, 0xf1f5f9, 0xe2e8f0, 0xcbd5e1, 0x94a3b8, 0x64748b, 0x475569, 0x334155,
            0x1e293b, 0x0f172a, 0x020617,
        ],
    ),
    (
        "gray",
        [
            0xf9fafb, 0xf3f4f6, 0xe5e7eb, 0xd1d5db, 0x9ca3af, 0x6b7280, 0x4b5563, 0x374151,
            0x1f2937, 0x111827, 0x030712,
        ],
    ),
    (
        "zinc",
        [
            0xfafafa, 0xf4f4f5, 0xe4e4e7, 0xd4d4d8, 0xa1a1aa, 0x71717a, 0x52525b, 0x3f3f46,
            0x27272a, 0x18181b, 0x09090b,
        ],
    ),
    (
        "red",
        [
            0xfef2f2, 0xfee2e2, 0xfecaca, 0xfca5a5, 0xf87171, 0xef4444, 0xdc2626, 0xb91c1c,
            0x991b1b, 0x7f1d1d, 0x450a0a,
        ],
    ),
    (
        "orange",
        [
            0xfff7ed, 0xffedd5, 0xfed7aa, 0xfdba74, 0xfb923c, 0xf97316, 0xea580c, 0xc2410c,
            0x9a3412, 0x7c2d12, 0x431407,
        ],
    ),
    (
        "amber",
        [
            0xfffbeb, 0xfef3c7, 0xfde68a, 0xfcd34d, 0xfbbf24, 0xf59e0b, 0xd97706, 0xb45309,
            0x92400e, 0x78350f, 0x451a03,
        ],
    ),
    (
        "yellow",
        [
            0xfefce8, 0xfef9c3, 0xfef08a, 0xfde047, 0xfacc15, 0xeab308, 0xca8a04, 0xa16207,
            0x854d0e, 0x713f12, 0x422006,
        ],
    ),
    (
        "green",
        [
            0xf0fdf4, 0xdcfce7, 0xbbf7d0, 0x86efac, 0x4ade80, 0x22c55e, 0x16a34a, 0x15803d,
            0x166534, 0x14532d, 0x052e16,
        ],
    ),
    (
        "emerald",
        [
            0xecfdf5, 0xd1fae5, 0xa7f3d0, 0x6ee7b7, 0x34d399, 0x10b981, 0x059669, 0x047857,
            0x065f46, 0x064e3b, 0x022c22,
        ],
    ),
    (
        "teal",
        [
            0xf0fdfa, 0xccfbf1, 0x99f6e4, 0x5eead4, 0x2dd4bf, 0x14b8a6, 0x0d9488, 0x0f766e,
            0x115e59, 0x134e4a, 0x042f2e,
        ],
    ),
    (
        "cyan",
        [
            0xecfeff, 0xcffafe, 0xa5f3fc, 0x67e8f9, 0x22d3ee, 0x06b6d4, 0x0891b2, 0x0e7490,
            0x155e75, 0x164e63, 0x083344,
        ],
    ),
    (
        "sky",
        [
            0xf0f9ff, 0xe0f2fe, 0xbae6fd, 0x7dd3fc, 0x38bdf8, 0x0ea5e9, 0x0284c7, 0x0369a1,
            0x075985, 0x0c4a6e, 0x082f49,
        ],
    ),
    (
        "blue",
        [
            0xeff6ff, 0xdbeafe, 0xbfdbfe, 0x93c5fd, 0x60a5fa, 0x3b82f6, 0x2563eb, 0x1d4ed8,
            0x1e40af, 0x1e3a8a, 0x172554,
        ],
    ),
    (
        "indigo",
        [
            0xeef2ff, 0xe0e7ff, 0xc7d2fe, 0xa5b4fc, 0x818cf8, 0x6366f1, 0x4f46e5, 0x4338ca,
            0x3730a3, 0x312e81, 0x1e1b4b,
        ],
    ),
    (
        "violet",
        [
            0xf5f3ff, 0xede9fe, 0xddd6fe, 0xc4b5fd, 0xa78bfa, 0x8b5cf6, 0x7c3aed, 0x6d28d9,
            0x5b21b6, 0x4c1d95, 0x2e1065,
        ],
    ),
    (
        "purple",
        [
            0xfaf5ff, 0xf3e8ff, 0xe9d5ff, 0xd8b4fe, 0xc084fc, 0xa855f7, 0x9333ea, 0x7e22ce,
            0x6b21a8, 0x581c87, 0x3b0764,
        ],
    ),
    (
        "fuchsia",
        [
            0xfdf4ff, 0xfae8ff, 0xf5d0fe, 0xf0abfc, 0xe879f9, 0xd946ef, 0xc026d3, 0xa21caf,
            0x86198f, 0x701a75, 0x4a044e,
        ],
    ),
    (
        "pink",
        [
            0xfdf2f8, 0xfce7f3, 0xfbcfe8, 0xf9a8d4, 0xf472b6, 0xec4899, 0xdb2777, 0xbe185d,
            0x9d174d, 0x831843, 0x500724,
        ],
    ),
    (
        "rose",
        [
            0xfff1f2, 0xffe4e6, 0xfecdd3, 0xfda4af, 0xfb7185, 0xf43f5e, 0xe11d48, 0xbe123c,
            0x9f1239, 0x881337, 0x4c0519,
        ],
    ),
];

/// Resolve a built-in Tailwind v3 palette color (`slate-900`, `white`, `black`, `transparent`) to `u32` ABGR.
pub fn palette_color(name: &str) -> Option<u32> {
    match name {
        "white" => return Some(abgr(255, 255, 255, 255)),
        "black" => return Some(abgr(0, 0, 0, 255)),
        "transparent" => return Some(abgr(0, 0, 0, 0)),
        _ => {}
    }
    let dash = name.rfind('-')?;
    if dash == 0 {
        return None;
    }
    let fam_name = &name[..dash];
    let shade_num: u16 = name[dash + 1..].parse().ok()?;
    let shade_idx = SHADES.iter().position(|&s| s == shade_num)?;
    let (_, fam) = PALETTE.iter().find(|(f, _)| *f == fam_name)?;
    let rgb = fam[shade_idx];
    Some(abgr(
        ((rgb >> 16) & 0xff) as u8,
        ((rgb >> 8) & 0xff) as u8,
        (rgb & 0xff) as u8,
        255,
    ))
}

/// Parse a `#rgb`, `#rgba`, `#rrggbb`, or `#rrggbbaa` string into `u32` ABGR.
pub fn parse_hex_color(hex_with_hash: &str) -> Option<u32> {
    let h = hex_with_hash.strip_prefix('#')?;
    if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match h.len() {
        3 => {
            let r = u8::from_str_radix(&h[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&h[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&h[2..3], 16).ok()? * 17;
            Some(abgr(r, g, b, 255))
        }
        4 => {
            let r = u8::from_str_radix(&h[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&h[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&h[2..3], 16).ok()? * 17;
            let a = u8::from_str_radix(&h[3..4], 16).ok()? * 17;
            Some(abgr(r, g, b, a))
        }
        6 => {
            let r = u8::from_str_radix(&h[0..2], 16).ok()?;
            let g = u8::from_str_radix(&h[2..4], 16).ok()?;
            let b = u8::from_str_radix(&h[4..6], 16).ok()?;
            Some(abgr(r, g, b, 255))
        }
        8 => {
            let r = u8::from_str_radix(&h[0..2], 16).ok()?;
            let g = u8::from_str_radix(&h[2..4], 16).ok()?;
            let b = u8::from_str_radix(&h[4..6], 16).ok()?;
            let a = u8::from_str_radix(&h[6..8], 16).ok()?;
            Some(abgr(r, g, b, a))
        }
        _ => None,
    }
}

/// Strict `#rgb` | `#rrggbb` | `#rrggbbaa` parser matching PocketJS `bareHexColor` (`bevel-[...]`).
pub(crate) fn bare_hex_color_strict(s: &str) -> Option<u32> {
    let h = s.strip_prefix('#')?;
    if !matches!(h.len(), 3 | 6 | 8) {
        return None;
    }
    parse_hex_color(s)
}

fn parse_alpha_component(s: &str) -> Option<u8> {
    let s = s.trim();
    if let Some(pct_str) = s.strip_suffix('%') {
        let pct = parse_non_neg_num(pct_str)?;
        if pct > 100.0 {
            return None;
        }
        return Some(js_math_round(255.0 * (pct / 100.0)).clamp(0.0, 255.0) as u8);
    }
    let v = parse_non_neg_num(s)?;
    if v > 1.0 {
        return None;
    }
    Some(js_math_round(255.0 * v).clamp(0.0, 255.0) as u8)
}

/// Parse `rgb(...)` or `rgba(...)` (comma or underscore/space separated, optional `/ alpha`).
pub fn parse_rgb_fn_color(raw: &str) -> Option<u32> {
    let inner = raw
        .strip_prefix("rgb(")
        .or_else(|| raw.strip_prefix("rgba("))?
        .strip_suffix(')')?
        .trim();
    if inner.is_empty() {
        return None;
    }
    // Modern CSS syntax: `rgb(17_34_51_/_50%)` or `rgb(17 34 51 / 0.5)` or `rgb(17,34,51)` / `rgba(17,34,51,0.5)`
    let normalized = inner.replace('_', " ");
    if let Some((rgb_part, alpha_part)) = normalized.split_once('/') {
        let comps: Vec<&str> = rgb_part
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|t| !t.is_empty())
            .collect();
        if comps.len() != 3 {
            return None;
        }
        let r: u8 = comps[0].parse().ok()?;
        let g: u8 = comps[1].parse().ok()?;
        let b: u8 = comps[2].parse().ok()?;
        let a = parse_alpha_component(alpha_part)?;
        return Some(abgr(r, g, b, a));
    }

    let comps: Vec<&str> = normalized
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    match comps.len() {
        3 => {
            let r: u8 = comps[0].parse().ok()?;
            let g: u8 = comps[1].parse().ok()?;
            let b: u8 = comps[2].parse().ok()?;
            Some(abgr(r, g, b, 255))
        }
        4 => {
            let r: u8 = comps[0].parse().ok()?;
            let g: u8 = comps[1].parse().ok()?;
            let b: u8 = comps[2].parse().ok()?;
            let a = parse_alpha_component(comps[3])?;
            Some(abgr(r, g, b, a))
        }
        _ => None,
    }
}

/// Arbitrary bracketed color: `[#777]`, `[#8899aa]`, `[#8899aaff]`, `[rgb(17,34,51)]`, `[rgba(255,0,170,0.5)]`.
pub fn arbitrary_color(part: &str) -> Option<u32> {
    let inner = part.strip_prefix('[')?.strip_suffix(']')?;
    if inner.starts_with('#') {
        parse_hex_color(inner)
    } else if inner.starts_with("rgb(") || inner.starts_with("rgba(") {
        parse_rgb_fn_color(inner)
    } else {
        None
    }
}

pub(crate) fn parse_non_neg_num(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut digits_before = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits_before += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let mut digits_after = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            digits_after += 1;
        }
        if digits_after == 0 {
            return None;
        }
        // Tailwind token numbers require at least one digit before `.` (e.g. `0.5`, `1.5`),
        // whereas CSS time/alpha allows `.5`. Allow `.5` here only if caller wants CSS numbers;
        // for strict Tailwind plainNum use `plain_num`.
        if digits_before == 0 && digits_after == 0 {
            return None;
        }
    } else if digits_before == 0 {
        return None;
    }
    if i != bytes.len() {
        return None;
    }
    let v: f64 = s.parse().ok()?;
    v.is_finite().then_some(v)
}

/// Strict Tailwind plain non-negative number (`^\d+(?:\.\d+)?$`).
pub(crate) fn plain_num(s: &str) -> Option<f64> {
    if !s.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    parse_non_neg_num(s)
}

fn parse_opacity_modifier(op_str: &str) -> Option<f64> {
    if let Some(inner) = op_str.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Some(pct_str) = inner.strip_suffix('%') {
            let pct = parse_non_neg_num(pct_str)?;
            return (pct <= 100.0).then_some(pct / 100.0);
        }
        let factor = parse_non_neg_num(inner)?;
        return (factor <= 1.0).then_some(factor);
    }
    let pct = plain_num(op_str)?;
    (pct <= 100.0).then_some(pct / 100.0)
}

/// Resolve a color utility suffix (`slate-900`, `slate-900/50`, `white/10`, `[#112233]`,
/// `[#ff00aa80]`, `[rgb(17,34,51)]`, or custom `theme_colors` entry) into `u32` ABGR.
pub fn resolve_color_value(
    part: &str,
    theme_colors: Option<&BTreeMap<String, u32>>,
) -> Option<u32> {
    // Locate optional `/opacity` modifier outside `[...]`.
    let search_from = if part.starts_with('[') {
        part.find(']')? + 1
    } else {
        0
    };
    let (base_part, opacity_mod) = if let Some(rel_slash) = part[search_from..].find('/') {
        let slash = search_from + rel_slash;
        (&part[..slash], Some(&part[slash + 1..]))
    } else {
        (part, None)
    };

    let base_color = theme_colors
        .and_then(|m| m.get(base_part).copied())
        .or_else(|| palette_color(base_part))
        .or_else(|| arbitrary_color(base_part))?;

    if let Some(op_str) = opacity_mod {
        let factor = parse_opacity_modifier(op_str)?;
        let base_a = ((base_color >> 24) & 0xff) as f64;
        let new_a = js_math_round(base_a * factor).clamp(0.0, 255.0) as u32;
        Some((base_color & 0x00ff_ffff) | (new_a << 24))
    } else {
        Some(base_color)
    }
}

// ---------------------------------------------------------------------------
// StyleRecord & AnimTimeline Data Structures (spec.ts)
// ---------------------------------------------------------------------------

/// One `(prop_id, raw_u32_payload)` entry inside a style variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StyleProp {
    pub prop: u8,
    pub value: u32,
}

/// Transition block on a `StyleRecord` (`12` bytes in `DCST`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StyleTransition {
    pub mask: u32,
    pub dur_ms: u16,
    pub delay_ms: u16,
    pub easing: u8,
}

/// Animation reference block on a `StyleRecord` (`3 + 2n` bytes in `DCST`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StyleAnimation {
    pub anims: Vec<u16>,
    pub loop_frames: u16,
}

/// Compiled style record for one unique class combination (`DCST` v2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StyleRecord {
    pub base: Vec<StyleProp>,
    pub focus: Vec<StyleProp>,
    pub active: Vec<StyleProp>,
    pub hover: Vec<StyleProp>,
    pub transition: Option<StyleTransition>,
    pub animation: Option<StyleAnimation>,
}

impl StyleRecord {
    /// Whether the record carries no variants, transition, or animation.
    pub fn is_empty(&self) -> bool {
        self.base.is_empty()
            && self.focus.is_empty()
            && self.active.is_empty()
            && self.hover.is_empty()
            && self.transition.is_none()
            && self.animation.is_none()
    }

    /// Look up a `StyleProp` value in `base`.
    pub fn base_prop(&self, prop_id: u8) -> Option<u32> {
        self.base
            .iter()
            .find(|p| p.prop == prop_id)
            .map(|p| p.value)
    }
}

/// One baked keyframe animation segment (`[t0, t1)` frame interval).
#[derive(Clone, Copy, Debug)]
pub struct AnimSegment {
    pub t0: u16,
    pub t1: u16,
    pub from: u32,
    pub to: u32,
    pub easing: u8,
    /// Present iff `easing == Easing::CubicBezier as u8`.
    pub bezier: Option<[f32; 4]>,
}

impl PartialEq for AnimSegment {
    fn eq(&self, other: &Self) -> bool {
        self.t0 == other.t0
            && self.t1 == other.t1
            && self.from == other.from
            && self.to == other.to
            && self.easing == other.easing
            && self.bezier_bits() == other.bezier_bits()
    }
}

impl Eq for AnimSegment {}

impl std::hash::Hash for AnimSegment {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.t0.hash(state);
        self.t1.hash(state);
        self.from.hash(state);
        self.to.hash(state);
        self.easing.hash(state);
        self.bezier_bits().hash(state);
    }
}

impl AnimSegment {
    #[inline]
    pub(crate) fn bezier_bits(&self) -> Option<[u32; 4]> {
        self.bezier.map(|b| {
            [
                b[0].to_bits(),
                b[1].to_bits(),
                b[2].to_bits(),
                b[3].to_bits(),
            ]
        })
    }
}

/// Per-property track inside a baked `AnimTimeline`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AnimTrack {
    pub prop: u8,
    pub segments: Vec<AnimSegment>,
}

/// Baked keyframe timeline entry in `DCST`'s `ANIM TABLE`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AnimTimeline {
    pub delay_frames: u16,
    pub period_frames: u16,
    /// `0` = infinite.
    pub iterations: u16,
    /// `ANIM_FILL_BACKWARDS | ANIM_FILL_FORWARDS`.
    pub fill: u8,
    pub tracks: Vec<AnimTrack>,
}
