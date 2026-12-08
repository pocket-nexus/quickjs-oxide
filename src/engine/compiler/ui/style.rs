//! The Tailwind subset, `DCST` v2 style table, `.pak` asset container, and
//! `.pkb` (`PKBD` v1 + `QJBC` v1) bundle codecs
//! (`docs/perceus-ui/implementation.md`, sections 2.9 and 8.3).

// Public items and re-exports in this module are consumed by sibling `compiler::ui`
// stages and re-exported from `engine::api::ui` when the UI pipeline links together.
#![allow(dead_code, unused_imports)]

mod animation;
mod dcst;
pub mod pak;
pub mod pkb;
mod spec;
mod tailwind;

#[cfg(test)]
mod tests;

pub use animation::{
    AnimationDef, KeyframeProps, KeyframeValue, Keyframes, ResolvedAnimation, ThemeConfig,
};
pub use dcst::{
    DecodedStyleTable, StyleTableError, StyleTableSummary, decode_style_table,
    decode_style_table_summary, encode_style_table, inspect_style_table,
};
pub use pak::{
    KEY_FONT_PREFIX, KEY_STYLES, PAK_ALIGN, PAK_ENTRY_SIZE, PAK_HEADER_SIZE, PAK_MAGIC,
    PAK_VERSION, PakBlob, PakError, baked_font_slots, explicit_font_slots, pack_pak,
    patch_pak_styles, patch_pak_with_dcst, unpack_pak,
};
pub use pkb::{
    BUNDLE_ALIGN, BUNDLE_FOOTER_SIZE, BUNDLE_HEADER_SIZE, BUNDLE_MAGIC, BUNDLE_SECTION_SIZE,
    BUNDLE_VERSION, ENGINE_ABI_BYTES, OXIDE_ENGINE_ABI_LABEL, PkbBundle, PkbError, PkbIdentity,
    PkbSection, QJBC_FLAGS, QJBC_HEADER_SIZE, QJBC_MAGIC, QJBC_VERSION, QjbcEnvelope,
    build_fingerprint_engine_abi, decode_identity, decode_qjbc_envelope, default_oxide_engine_abi,
    encode_identity, encode_qjbc_envelope, pack_pkb, repack_pkb_for_oxide, unpack_pkb,
    unpack_pkb_with_options,
};
pub use spec::{
    ANIM_BEZIER_EXTRA_SIZE, ANIM_ENTRY_HEADER_SIZE, ANIM_FILL_BACKWARDS, ANIM_FILL_FORWARDS,
    ANIM_SEGMENT_SIZE, ANIMATABLE, Align, AnimSegment, AnimTimeline, AnimTrack, AppFontSlotBinding,
    Contain, Cursor, DEFAULT_FONT_SLOT, Display, Easing, FONT_PX, FlexDir, FontSlotInfo, GradDir,
    Justify, LARGE_FONT_BOLD_SLOT, LARGE_FONT_PX, LARGE_FONT_REGULAR_SLOT,
    MAX_CONDITIONAL_COMBINATIONS, MAX_FONT_SLOTS, MONO_FONT_PX, MONO_SLOT_BASE, Overflow, PALETTE,
    PosType, SCREEN_H, SCREEN_W, SHADES, SIZE_FULL, SMALL_FONT_BOLD_SLOT, SMALL_FONT_PX,
    SMALL_FONT_REGULAR_SLOT, STYLE_HAS_ANIMATION, STYLE_HAS_TRANSITION, STYLE_HEADER_SIZE,
    STYLE_ID_NONE, STYLE_MAGIC, STYLE_PROP_RECORD_SIZE, STYLE_TRANSITION_SIZE,
    STYLE_VARIANT_ACTIVE, STYLE_VARIANT_BASE, STYLE_VARIANT_FOCUS, STYLE_VARIANT_HOVER,
    STYLE_VERSION, StyleAnimation, StyleProp, StyleRecord, StyleTransition, TEXT_SIZE_PX,
    TRANSITION_MASK_ALL, TextAlign, ValueKind, abgr, anim_bit, arbitrary_color, bits_f32, enums,
    f32_bits, font_slot_for, font_slot_info, is_animatable, is_layout_dirtying, palette_color,
    parse_hex_color, parse_rgb_fn_color, prop, prop_by_name, prop_name, prop_value_kind,
    resolve_color_value, text_size_px,
};
pub use tailwind::{
    ClassSegment, CompiledStyles, DiagnosticSeverity, EnumeratedClassCombination, StyleCompiler,
    StyleDiagnostic, StyleDiagnosticCode, StyleTableBuilder, StyleTextEdit,
    canonicalize_class_tokens, compile_classes, compile_classes_with_theme, parse_class_literal,
    scan_class_tokens, suggest_closest_utility, suspect_class_literal, transition_color_mask,
    transition_default_mask, transition_opacity_mask, transition_transform_mask, unknown_utilities,
    unknown_utilities_with_theme,
};
