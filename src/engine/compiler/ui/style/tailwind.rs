//! Tailwind v3 subset compiler, variant folder, conditional class enumerator,
//! canonical deduplicator, and `PUI501` / `PUI502` / `PUI503` diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;

use super::animation::{AnimationBaker, KeyframeValue, ThemeConfig, parse_time};
use super::dcst::{StyleTableError, encode_style_table};
use super::spec::{
    Align, AnimTimeline, Contain, Cursor, DEFAULT_FONT_SLOT, Display, Easing, FlexDir, GradDir,
    Justify, MAX_CONDITIONAL_COMBINATIONS, Overflow, PALETTE, PosType, SHADES, SIZE_FULL,
    STYLE_ID_NONE, StyleAnimation, StyleProp, StyleRecord, StyleTransition, TRANSITION_MASK_ALL,
    TextAlign, anim_bit, bare_hex_color_strict, f32_bits, f32_bits_f64, font_slot_for, plain_num,
    prop, resolve_color_value, text_size_px,
};

// ---------------------------------------------------------------------------
// Diagnostics (PUI501, PUI502, PUI503)
// ---------------------------------------------------------------------------

/// Perceus-UI style compiler diagnostic codes (`docs/perceus-ui/programming-model.md` §13, §16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StyleDiagnosticCode {
    /// `PUI501`: unsupported variant (only `focus:` and `active:` are supported natively).
    Pui501,
    /// `PUI502`: conditional class expression exceeds 256 combinations.
    Pui502,
    /// `PUI503`: unknown class utility or invalid utility constraint.
    Pui503,
}

impl StyleDiagnosticCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pui501 => "PUI501",
            Self::Pui502 => "PUI502",
            Self::Pui503 => "PUI503",
        }
    }

    pub const fn doc_url(self) -> &'static str {
        "docs/perceus-ui/programming-model.md#13-styles"
    }
}

impl fmt::Display for StyleDiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Severity of a style compiler diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

/// Machine-applicable text replacement within a class literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleTextEdit {
    pub range: Range<usize>,
    pub replacement: String,
}

/// Structured style compiler diagnostic (`PUI501`, `PUI502`, `PUI503`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleDiagnostic {
    pub code: StyleDiagnosticCode,
    pub severity: DiagnosticSeverity,
    /// Offending token text (empty for expression-wide diagnostics like `PUI502`).
    pub token: String,
    /// Exact UTF-8 byte offset range `start..end` within the class literal.
    pub span: Range<usize>,
    /// One-sentence explanation of the cause.
    pub message: String,
    /// Suggested replacement class token, if available.
    pub suggestion: Option<String>,
    /// Machine-applicable text edit within the class literal.
    pub edit: Option<Box<StyleTextEdit>>,
}

impl StyleDiagnostic {
    pub(crate) fn error(
        code: StyleDiagnosticCode,
        token: impl Into<String>,
        span: Range<usize>,
        message: impl Into<String>,
        suggestion: Option<String>,
    ) -> Self {
        let edit = suggestion.as_ref().map(|rep| {
            Box::new(StyleTextEdit {
                range: span.clone(),
                replacement: rep.clone(),
            })
        });
        Self {
            code,
            severity: DiagnosticSeverity::Error,
            token: token.into(),
            span,
            message: message.into(),
            suggestion,
            edit,
        }
    }

    /// Link to the Perceus-UI programming model section for this diagnostic code.
    pub const fn doc_url(&self) -> &'static str {
        self.code.doc_url()
    }
}

impl fmt::Display for StyleDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}[{}..{}]: {}",
            self.code, self.span.start, self.span.end, self.message
        )?;
        if let Some(sug) = &self.suggestion {
            write!(f, " (did you mean `{sug}`?)")?;
        }
        Ok(())
    }
}

impl std::error::Error for StyleDiagnostic {}

// ---------------------------------------------------------------------------
// Transition Masks & Lookup Tables (tailwind.ts)
// ---------------------------------------------------------------------------

fn mask_of(props: &[u8]) -> u32 {
    let mut m = 0u32;
    for &p in props {
        let bit = anim_bit(p).expect("transition mask prop must be animatable");
        assert!(bit < 32, "transition mask prop bit must be < 32");
        m |= 1u32 << bit;
    }
    m
}

pub fn transition_color_mask() -> u32 {
    mask_of(&[
        prop::BG_COLOR,
        prop::GRAD_FROM,
        prop::GRAD_TO,
        prop::BORDER_COLOR,
        prop::TEXT_COLOR,
    ])
}

pub fn transition_opacity_mask() -> u32 {
    mask_of(&[prop::OPACITY])
}

pub fn transition_transform_mask() -> u32 {
    mask_of(&[
        prop::TRANSLATE_X,
        prop::TRANSLATE_Y,
        prop::SCALE,
        prop::ROTATE,
        prop::SCALE_X,
        prop::SCALE_Y,
    ])
}

pub fn transition_default_mask() -> u32 {
    transition_color_mask() | transition_opacity_mask() | transition_transform_mask()
}

fn justify_value(rest: &str) -> Option<u32> {
    match rest {
        "start" => Some(Justify::Start as u32),
        "center" => Some(Justify::Center as u32),
        "end" => Some(Justify::End as u32),
        "between" => Some(Justify::Between as u32),
        "around" => Some(Justify::Around as u32),
        _ => None,
    }
}

fn items_value(rest: &str) -> Option<u32> {
    match rest {
        "start" => Some(Align::Start as u32),
        "center" => Some(Align::Center as u32),
        "end" => Some(Align::End as u32),
        "stretch" => Some(Align::Stretch as u32),
        _ => None,
    }
}

fn rounded_scale(rest: &str) -> Option<f64> {
    match rest {
        "none" => Some(0.0),
        "sm" => Some(2.0),
        "md" => Some(6.0),
        "lg" => Some(8.0),
        "xl" => Some(12.0),
        _ => None,
    }
}

fn shadow_value(tok: &str) -> Option<u32> {
    match tok {
        "shadow-none" => Some(0),
        "shadow" => Some(1),
        "shadow-md" => Some(2),
        "shadow-lg" => Some(3),
        _ => None,
    }
}

fn grad_dir_value(dir: &str) -> Option<u32> {
    match dir {
        "t" => Some(GradDir::ToTop as u32),
        "b" => Some(GradDir::ToBottom as u32),
        "l" => Some(GradDir::ToLeft as u32),
        "r" => Some(GradDir::ToRight as u32),
        _ => None,
    }
}

fn ease_value(rest: &str) -> Option<u8> {
    match rest {
        "linear" => Some(Easing::Linear as u8),
        "in" => Some(Easing::EaseIn as u8),
        "out" => Some(Easing::EaseOut as u8),
        "in-out" => Some(Easing::EaseInOut as u8),
        "spring" => Some(Easing::Spring as u8),
        "out-back" => Some(Easing::OutBack as u8),
        _ => None,
    }
}

fn text_align_value(rest: &str) -> Option<u32> {
    match rest {
        "left" => Some(TextAlign::Left as u32),
        "center" => Some(TextAlign::Center as u32),
        "right" => Some(TextAlign::Right as u32),
        _ => None,
    }
}

fn origin_values(rest: &str) -> Option<(f64, f64)> {
    match rest {
        "center" => Some((0.0, 0.0)),
        "top" => Some((0.0, -0.5)),
        "bottom" => Some((0.0, 0.5)),
        "left" => Some((-0.5, 0.0)),
        "right" => Some((0.5, 0.0)),
        "top-left" => Some((-0.5, -0.5)),
        "top-right" => Some((0.5, -0.5)),
        "bottom-left" => Some((-0.5, 0.5)),
        "bottom-right" => Some((0.5, 0.5)),
        _ => None,
    }
}

struct SpacingPropEntry {
    prefix: &'static str,
    props: &'static [u8],
    allow_negative_prefix: bool,
}

// Ordered longest-prefix first so `inset-x-2` matches `inset-x` before `inset`.
const SPACING_PROPS: &[SpacingPropEntry] = &[
    SpacingPropEntry {
        prefix: "translate-x",
        props: &[prop::TRANSLATE_X],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "translate-y",
        props: &[prop::TRANSLATE_Y],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "inset-x",
        props: &[prop::INSET_R, prop::INSET_L],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "inset-y",
        props: &[prop::INSET_T, prop::INSET_B],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "inset",
        props: &[prop::INSET_T, prop::INSET_R, prop::INSET_B, prop::INSET_L],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "bottom",
        props: &[prop::INSET_B],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "right",
        props: &[prop::INSET_R],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "min-w",
        props: &[prop::MIN_W],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "min-h",
        props: &[prop::MIN_H],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "max-w",
        props: &[prop::MAX_W],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "max-h",
        props: &[prop::MAX_H],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "basis",
        props: &[prop::BASIS],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "left",
        props: &[prop::INSET_L],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "top",
        props: &[prop::INSET_T],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "gap",
        props: &[prop::GAP],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "px",
        props: &[prop::PADDING_R, prop::PADDING_L],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "py",
        props: &[prop::PADDING_T, prop::PADDING_B],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "pt",
        props: &[prop::PADDING_T],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "pr",
        props: &[prop::PADDING_R],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "pb",
        props: &[prop::PADDING_B],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "pl",
        props: &[prop::PADDING_L],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "p",
        props: &[
            prop::PADDING_T,
            prop::PADDING_R,
            prop::PADDING_B,
            prop::PADDING_L,
        ],
        allow_negative_prefix: false,
    },
    SpacingPropEntry {
        prefix: "mx",
        props: &[prop::MARGIN_R, prop::MARGIN_L],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "my",
        props: &[prop::MARGIN_T, prop::MARGIN_B],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "mt",
        props: &[prop::MARGIN_T],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "mr",
        props: &[prop::MARGIN_R],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "mb",
        props: &[prop::MARGIN_B],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "ml",
        props: &[prop::MARGIN_L],
        allow_negative_prefix: true,
    },
    SpacingPropEntry {
        prefix: "m",
        props: &[
            prop::MARGIN_T,
            prop::MARGIN_R,
            prop::MARGIN_B,
            prop::MARGIN_L,
        ],
        allow_negative_prefix: true,
    },
];

const ARBITRARY_F32_PROPS: &[(&str, u8, bool)] = &[
    ("rotate-x", prop::ROTATE_X, true),
    ("rotate-y", prop::ROTATE_Y, true),
    ("translate-z", prop::TRANSLATE_Z, false),
    ("arc-start", prop::ARC_START, true),
    ("arc-sweep", prop::ARC_SWEEP, true),
    ("arc-width", prop::ARC_WIDTH, false),
    ("skew-x", prop::SKEW_X, true),
];

/// Parse `[123]` or `[-10px]` (matching `/^\[(-?\d+(?:\.\d+)?)(?:px)?\]$/`).
fn parse_arbitrary_px(part: &str) -> Option<f64> {
    let inner = part.strip_prefix('[')?.strip_suffix(']')?;
    let num_part = inner.strip_suffix("px").unwrap_or(inner);
    let abs_part = num_part.strip_prefix('-').unwrap_or(num_part);
    let mag = plain_num(abs_part)?;
    Some(if num_part.starts_with('-') { -mag } else { mag })
}

/// Parse `[45]`, `[-40px]`, or `[-12deg]` for angle/3D arbitrary utilities.
fn parse_arbitrary_f32(part: &str, allow_deg: bool) -> Option<f64> {
    if let Some(v) = parse_arbitrary_px(part) {
        return Some(v);
    }
    if allow_deg {
        let inner = part.strip_prefix('[')?.strip_suffix(']')?;
        let num_part = inner.strip_suffix("deg")?;
        let abs_part = num_part.strip_prefix('-').unwrap_or(num_part);
        let mag = plain_num(abs_part)?;
        return Some(if num_part.starts_with('-') { -mag } else { mag });
    }
    None
}

/// Resolve a spacing-scale value (`2` -> `8.0`, `px` -> `1.0`, `[123px]` -> `123.0`, or theme override).
fn parse_spacing(part: &str, theme: &ThemeConfig) -> Option<f64> {
    if let Some(&custom) = theme.spacing.get(part) {
        return Some(custom);
    }
    if let Some(arb) = parse_arbitrary_px(part) {
        return Some(arb);
    }
    if part == "px" {
        return Some(1.0);
    }
    plain_num(part).map(|n| n * 4.0)
}

/// Parse standard Tailwind fraction (`1/2`, `1/3`, `2/3`, `1/4`, `3/4`, ..., `11/12`).
fn parse_fraction(part: &str) -> Option<f64> {
    let (n_str, d_str) = part.split_once('/')?;
    if n_str.is_empty()
        || d_str.is_empty()
        || !n_str.bytes().all(|b| b.is_ascii_digit())
        || !d_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let n: u32 = n_str.parse().ok()?;
    let d: u32 = d_str.parse().ok()?;
    if matches!(d, 2 | 3 | 4 | 5 | 6 | 12) && n > 0 && n < d {
        Some(f64::from(n) / f64::from(d))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Per-Variant Accumulator & Token Parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VariantKind {
    Base,
    Focus,
    Active,
    Hover,
}

#[derive(Default)]
struct VariantAcc {
    decls: Vec<(u8, u32)>,
    mono: Option<bool>,
    size_px: Option<u32>,
    bold: Option<bool>,
    face: Option<String>,
    font_span: Option<Range<usize>>,
    tracking_wide: bool,
    rounded_full: Option<Range<usize>>,
    pinned_w: Option<f64>,
    pinned_h: Option<f64>,
    bevel_span: Option<Range<usize>>,
    rounded_span: Option<Range<usize>>,
}

#[derive(Default)]
struct TransitionAcc {
    mask: Option<u32>,
    dur_ms: Option<u16>,
    delay_ms: Option<u16>,
    easing: Option<u8>,
}

#[derive(Default)]
struct AnimAcc {
    ids: Vec<u16>,
    loop_frames: u16,
    loop_span: Option<Range<usize>>,
}

fn parse_utility(
    tok: &str,
    span: &Range<usize>,
    acc: &mut VariantAcc,
    theme: &ThemeConfig,
) -> bool {
    let d = &mut acc.decls;

    match tok {
        "flex" => {
            d.push((prop::DISPLAY, Display::Flex as u32));
            return true;
        }
        "flex-row" => {
            d.push((prop::FLEX_DIR, FlexDir::Row as u32));
            return true;
        }
        "flex-col" => {
            d.push((prop::FLEX_DIR, FlexDir::Col as u32));
            return true;
        }
        "flex-wrap" => {
            d.push((prop::FLEX_WRAP, 1));
            return true;
        }
        "flex-nowrap" => {
            d.push((prop::FLEX_WRAP, 0));
            return true;
        }
        "flex-1" => {
            d.push((prop::GROW, f32_bits(1.0)));
            d.push((prop::SHRINK, f32_bits(1.0)));
            d.push((prop::BASIS, f32_bits(0.0)));
            return true;
        }
        "grow" => {
            d.push((prop::GROW, f32_bits(1.0)));
            return true;
        }
        "grow-0" => {
            d.push((prop::GROW, f32_bits(0.0)));
            return true;
        }
        "shrink" => {
            d.push((prop::SHRINK, f32_bits(1.0)));
            return true;
        }
        "shrink-0" => {
            d.push((prop::SHRINK, f32_bits(0.0)));
            return true;
        }
        "absolute" => {
            d.push((prop::POS_TYPE, PosType::Absolute as u32));
            return true;
        }
        "relative" => {
            d.push((prop::POS_TYPE, PosType::Relative as u32));
            return true;
        }
        "hidden" => {
            d.push((prop::DISPLAY, Display::None as u32));
            return true;
        }
        "overflow-hidden" => {
            d.push((prop::OVERFLOW, Overflow::Hidden as u32));
            return true;
        }
        "overflow-visible" => {
            d.push((prop::OVERFLOW, Overflow::Visible as u32));
            return true;
        }
        "contain-strict" => {
            d.push((prop::CONTAIN, Contain::Strict as u32));
            return true;
        }
        "layout-baked" => {
            d.push((prop::CONTAIN, Contain::Baked as u32));
            return true;
        }
        "w-full" => {
            d.push((prop::WIDTH, f32_bits(SIZE_FULL)));
            acc.pinned_w = None;
            return true;
        }
        "h-full" => {
            d.push((prop::HEIGHT, f32_bits(SIZE_FULL)));
            acc.pinned_h = None;
            return true;
        }
        "rounded" => {
            d.push((prop::RADIUS, f32_bits(4.0)));
            acc.rounded_span.get_or_insert_with(|| span.clone());
            return true;
        }
        "rounded-full" => {
            acc.rounded_full = Some(span.clone());
            acc.rounded_span.get_or_insert_with(|| span.clone());
            return true;
        }
        "border" => {
            d.push((prop::BORDER_WIDTH, f32_bits(1.0)));
            return true;
        }
        "border-0" => {
            d.push((prop::BORDER_WIDTH, f32_bits(0.0)));
            return true;
        }
        "font-bold" => {
            acc.bold = Some(true);
            acc.font_span = Some(span.clone());
            return true;
        }
        "font-normal" => {
            acc.bold = Some(false);
            acc.font_span = Some(span.clone());
            return true;
        }
        "font-mono" => {
            acc.mono = Some(true);
            acc.font_span = Some(span.clone());
            return true;
        }
        "tracking-wide" => {
            acc.tracking_wide = true;
            return true;
        }
        "cursor-default" => {
            d.push((prop::CURSOR, Cursor::Default as u32));
            return true;
        }
        "cursor-pointer" => {
            d.push((prop::CURSOR, Cursor::Pointer as u32));
            return true;
        }
        "cursor-text" => {
            d.push((prop::CURSOR, Cursor::Text as u32));
            return true;
        }
        "cursor-not-allowed" => {
            d.push((prop::CURSOR, Cursor::NotAllowed as u32));
            return true;
        }
        "text-wrap" => {
            d.push((prop::TEXT_WRAP, 1));
            return true;
        }
        "text-nowrap" => {
            d.push((prop::TEXT_WRAP, 0));
            return true;
        }
        _ => {}
    }

    if let Some(sh) = shadow_value(tok) {
        d.push((prop::SHADOW, sh));
        return true;
    }

    if let Some(face_name) = tok.strip_prefix("font-")
        && theme.font_faces.contains(face_name)
    {
        acc.face = Some(face_name.to_owned());
        acc.font_span = Some(span.clone());
        return true;
    }

    // Optional negative prefix `-` on signed utilities (`-top-2`, `-mt-1`, `-translate-x-4`, `-rotate-45`, `-z-10`).
    if let Some(pos_tok) = tok.strip_prefix('-') {
        if pos_tok.is_empty() || pos_tok.starts_with('-') || pos_tok.contains('[') {
            return false;
        }
        for entry in SPACING_PROPS {
            if !entry.allow_negative_prefix {
                continue;
            }
            if let Some(rest) = pos_tok.strip_prefix(entry.prefix)
                && let Some(val_str) = rest.strip_prefix('-')
                && let Some(v) = parse_spacing(val_str, theme)
            {
                let neg_bits = f32_bits_f64(if v == 0.0 { 0.0 } else { -v });
                for &p in entry.props {
                    d.push((p, neg_bits));
                }
                return true;
            }
        }
        if let Some(val_str) = pos_tok.strip_prefix("rotate-")
            && let Some(v) = plain_num(val_str)
        {
            d.push((prop::ROTATE, f32_bits_f64(if v == 0.0 { 0.0 } else { -v })));
            return true;
        }
        if let Some(val_str) = pos_tok.strip_prefix("z-")
            && let Some(v) = plain_num(val_str)
            && v.fract() == 0.0
        {
            let neg_z = -(v as i32);
            d.push((prop::Z_INDEX, neg_z as u32));
            return true;
        }
        return false;
    }

    let Some(dash) = tok.find('-') else {
        return false;
    };
    if dash == 0 {
        return false;
    }

    // Spacing-family prefixes (`gap-*`, `p-*`, `m-*`, `inset-*`, `top-*`, `min-w-*`, `translate-x-*`, ...)
    for entry in SPACING_PROPS {
        if let Some(rest) = tok.strip_prefix(entry.prefix)
            && let Some(val_str) = rest.strip_prefix('-')
            && let Some(v) = parse_spacing(val_str, theme)
        {
            let bits = f32_bits_f64(v);
            for &p in entry.props {
                d.push((p, bits));
            }
            return true;
        }
    }

    // `scale-x-*`, `scale-y-*`
    for (prefix, prop_id) in [("scale-x-", prop::SCALE_X), ("scale-y-", prop::SCALE_Y)] {
        if let Some(val_str) = tok.strip_prefix(prefix) {
            if let Some(v) = plain_num(val_str) {
                d.push((prop_id, f32_bits_f64(v / 100.0)));
                return true;
            }
            if let Some(inner) = val_str.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                && let Some(v) = plain_num(inner)
            {
                d.push((prop_id, f32_bits_f64(v)));
                return true;
            }
        }
    }

    // Arbitrary-only f32 utilities (`rotate-x-[N]`, `rotate-y-[N]`, `translate-z-[N]`, `arc-*-[N]`, `skew-x-[N]`)
    for &(prefix, prop_id, allow_deg) in ARBITRARY_F32_PROPS {
        if let Some(rest) = tok.strip_prefix(prefix)
            && let Some(val_str) = rest.strip_prefix('-')
            && val_str.starts_with('[')
        {
            let Some(v) = parse_arbitrary_f32(val_str, allow_deg) else {
                return false;
            };
            d.push((prop_id, f32_bits_f64(v)));
            return true;
        }
    }

    let head = &tok[..dash];
    let rest = &tok[dash + 1..];

    match head {
        "w" | "h" => {
            if let Some(v) = parse_spacing(rest, theme) {
                if v < 0.0 {
                    return false;
                }
                d.push((
                    if head == "w" {
                        prop::WIDTH
                    } else {
                        prop::HEIGHT
                    },
                    f32_bits_f64(v),
                ));
                if head == "w" {
                    acc.pinned_w = Some(v);
                } else {
                    acc.pinned_h = Some(v);
                }
                return true;
            }
            if let Some(frac) = parse_fraction(rest) {
                d.push((
                    if head == "w" {
                        prop::WIDTH
                    } else {
                        prop::HEIGHT
                    },
                    f32_bits_f64(-frac),
                ));
                if head == "w" {
                    acc.pinned_w = None;
                } else {
                    acc.pinned_h = None;
                }
                return true;
            }
            false
        }
        "justify" => {
            let Some(v) = justify_value(rest) else {
                return false;
            };
            d.push((prop::JUSTIFY, v));
            true
        }
        "items" => {
            let Some(v) = items_value(rest) else {
                return false;
            };
            d.push((prop::ALIGN, v));
            true
        }
        "z" => {
            let Some(v) = plain_num(rest) else {
                return false;
            };
            d.push((prop::Z_INDEX, (v as i64) as u32));
            true
        }
        "bg" => {
            if let Some(dir) = rest.strip_prefix("gradient-to-")
                && let Some(gd) = grad_dir_value(dir)
            {
                d.push((prop::GRAD_DIR, gd));
                return true;
            }
            let Some(c) = resolve_color_value(rest, Some(&theme.colors)) else {
                return false;
            };
            d.push((prop::BG_COLOR, c));
            true
        }
        "from" | "via" | "to" => {
            let Some(c) = resolve_color_value(rest, Some(&theme.colors)) else {
                return false;
            };
            match head {
                "from" => d.push((prop::GRAD_FROM, c)),
                "via" => {
                    d.push((prop::GRAD_VIA, c));
                    d.push((prop::GRAD_VIA_POS, f32_bits(0.5)));
                }
                _ => d.push((prop::GRAD_TO, c)),
            }
            true
        }
        "rounded" => {
            if let Some(r) = rounded_scale(rest) {
                d.push((prop::RADIUS, f32_bits_f64(r)));
                if r > 0.0 {
                    acc.rounded_span.get_or_insert_with(|| span.clone());
                }
                return true;
            }
            if rest.starts_with('[')
                && let Some(v) = parse_spacing(rest, theme)
                && v >= 0.0
            {
                d.push((prop::RADIUS, f32_bits_f64(v)));
                acc.rounded_span.get_or_insert_with(|| span.clone());
                return true;
            }
            false
        }
        "bevel" => {
            if let Some(w_part) = rest.strip_prefix("w-") {
                if !w_part.starts_with('[') {
                    return false;
                }
                let Some(w) = parse_spacing(w_part, theme) else {
                    return false;
                };
                if w <= 0.0 {
                    return false;
                }
                d.push((prop::BEVEL_WIDTH, f32_bits_f64(w)));
                acc.bevel_span.get_or_insert_with(|| span.clone());
                return true;
            }
            let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
                return false;
            };
            let parts: Vec<&str> = inner.split(',').collect();
            if parts.len() != 2 && parts.len() != 4 {
                return false;
            }
            let ring_props = [
                prop::BEVEL_OUTER_LIGHT,
                prop::BEVEL_OUTER_DARK,
                prop::BEVEL_INNER_LIGHT,
                prop::BEVEL_INNER_DARK,
            ];
            let mut ring_decls = Vec::with_capacity(parts.len());
            for (i, part) in parts.iter().enumerate() {
                let Some(c) = bare_hex_color_strict(part) else {
                    return false;
                };
                ring_decls.push((ring_props[i], c));
            }
            d.extend(ring_decls);
            acc.bevel_span.get_or_insert_with(|| span.clone());
            true
        }
        "opacity" => {
            if let Some(v) = plain_num(rest)
                && v <= 100.0
            {
                d.push((prop::OPACITY, f32_bits_f64(v / 100.0)));
                return true;
            }
            if let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                && let Some(v) = plain_num(inner)
                && v <= 1.0
            {
                d.push((prop::OPACITY, f32_bits_f64(v)));
                return true;
            }
            false
        }
        "border" => {
            if matches!(rest, "2" | "4" | "8")
                && let Some(w) = plain_num(rest)
            {
                d.push((prop::BORDER_WIDTH, f32_bits_f64(w)));
                return true;
            }
            if rest.starts_with('[') && !rest.starts_with("[#") && !rest.starts_with("[rgb") {
                let Some(w) = parse_spacing(rest, theme) else {
                    return false;
                };
                d.push((prop::BORDER_WIDTH, f32_bits_f64(w)));
                return true;
            }
            let Some(c) = resolve_color_value(rest, Some(&theme.colors)) else {
                return false;
            };
            d.push((prop::BORDER_COLOR, c));
            d.push((prop::BORDER_WIDTH, f32_bits(1.0)));
            true
        }
        "text" => {
            if let Some(align) = text_align_value(rest) {
                d.push((prop::TEXT_ALIGN, align));
                return true;
            }
            if let Some(px) = text_size_px(rest) {
                acc.size_px = Some(px);
                acc.font_span = Some(span.clone());
                return true;
            }
            if let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let digits = inner.strip_suffix("px").unwrap_or(inner);
                if (1..=3).contains(&digits.len())
                    && digits.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(px) = digits.parse::<u32>()
                {
                    acc.size_px = Some(px);
                    acc.font_span = Some(span.clone());
                    return true;
                }
            }
            let Some(c) = resolve_color_value(rest, Some(&theme.colors)) else {
                return false;
            };
            d.push((prop::TEXT_COLOR, c));
            true
        }
        "leading" => {
            let Some(v) = parse_spacing(rest, theme) else {
                return false;
            };
            d.push((prop::LINE_HEIGHT, f32_bits_f64(v)));
            true
        }
        "tracking" => {
            if rest.starts_with('[')
                && let Some(v) = parse_arbitrary_px(rest)
            {
                d.push((prop::TRACKING, f32_bits_f64(v)));
                return true;
            }
            false
        }
        "scale" => {
            if let Some(v) = plain_num(rest) {
                d.push((prop::SCALE, f32_bits_f64(v / 100.0)));
                return true;
            }
            if let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                && let Some(v) = plain_num(inner)
            {
                d.push((prop::SCALE, f32_bits_f64(v)));
                return true;
            }
            false
        }
        "rotate" => {
            if let Some(v) = plain_num(rest) {
                d.push((prop::ROTATE, f32_bits_f64(v)));
                return true;
            }
            if rest.starts_with('[')
                && let Some(v) = parse_arbitrary_f32(rest, true)
            {
                d.push((prop::ROTATE, f32_bits_f64(v)));
                return true;
            }
            false
        }
        "origin" => {
            let Some((ox, oy)) = origin_values(rest) else {
                return false;
            };
            d.push((prop::ORIGIN_X, f32_bits_f64(ox)));
            d.push((prop::ORIGIN_Y, f32_bits_f64(oy)));
            true
        }
        "perspective" => {
            if !rest.starts_with('[') {
                return false;
            }
            let Some(v) = parse_spacing(rest, theme) else {
                return false;
            };
            if v <= 0.0 {
                return false;
            }
            d.push((prop::PERSPECTIVE, f32_bits_f64(v)));
            true
        }
        _ => false,
    }
}

fn parse_motion(tok: &str, tr: &mut TransitionAcc) -> bool {
    match tok {
        "transition" => {
            tr.mask = Some(transition_default_mask());
            return true;
        }
        "transition-all" => {
            tr.mask = Some(TRANSITION_MASK_ALL);
            return true;
        }
        "transition-colors" => {
            tr.mask = Some(transition_color_mask());
            return true;
        }
        "transition-opacity" => {
            tr.mask = Some(transition_opacity_mask());
            return true;
        }
        "transition-transform" => {
            tr.mask = Some(transition_transform_mask());
            return true;
        }
        _ => {}
    }
    let Some((head, rest)) = tok.split_once('-') else {
        return false;
    };
    if head.is_empty() {
        return false;
    }
    if head == "duration" || head == "delay" {
        let Some(v) = plain_num(rest) else {
            return false;
        };
        if v > 65535.0 {
            return false;
        }
        if head == "duration" {
            tr.dur_ms = Some(v as u16);
        } else {
            tr.delay_ms = Some(v as u16);
        }
        return true;
    }
    if head == "ease" {
        let Some(e) = ease_value(rest) else {
            return false;
        };
        tr.easing = Some(e);
        return true;
    }
    false
}

enum AnimTokenResult {
    NotAnim,
    Parsed,
    HardError(String),
}

fn is_loop_time_shape(s: &str) -> bool {
    let num = if let Some(n) = s.strip_suffix("ms") {
        n
    } else if let Some(n) = s.strip_suffix('s') {
        n
    } else {
        return false;
    };
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn parse_animation(
    tok: &str,
    span: &Range<usize>,
    acc: &mut AnimAcc,
    baker: &mut AnimationBaker,
) -> AnimTokenResult {
    let Some(rest) = tok.strip_prefix("animate-") else {
        return AnimTokenResult::NotAnim;
    };
    if let Some(loop_inner) = rest
        .strip_prefix("loop-[")
        .and_then(|s| s.strip_suffix(']'))
    {
        if !is_loop_time_shape(loop_inner) {
            return AnimTokenResult::NotAnim;
        }
        if parse_time(loop_inner).is_none() {
            return AnimTokenResult::NotAnim;
        }
        match baker.loop_to_frames(
            &KeyframeValue::Str(loop_inner.to_owned()),
            &format!("`{tok}`"),
        ) {
            Ok(frames) => {
                acc.loop_frames = frames;
                acc.loop_span = Some(span.clone());
                return AnimTokenResult::Parsed;
            }
            Err(msg) => return AnimTokenResult::HardError(msg),
        }
    }

    match baker.resolve_animation(rest) {
        Ok(Some(resolved)) => {
            acc.ids.extend(resolved.anims);
            if resolved.loop_frames > 0 {
                acc.loop_frames = resolved.loop_frames;
            }
            AnimTokenResult::Parsed
        }
        Ok(None) => AnimTokenResult::NotAnim,
        Err(msg) => AnimTokenResult::HardError(msg),
    }
}

fn dedupe_props(decls: Vec<(u8, u32)>) -> Vec<StyleProp> {
    let mut map = BTreeMap::new();
    for (p, v) in decls {
        map.insert(p, v);
    }
    map.into_iter()
        .map(|(prop_id, value)| StyleProp {
            prop: prop_id,
            value,
        })
        .collect()
}

/// Tokenize a class literal into `(token_slice, utf8_byte_range)` pairs in source order.
pub fn scan_class_tokens(literal: &str) -> Vec<(&str, Range<usize>)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in literal.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                out.push((&literal[s..idx], s..idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        out.push((&literal[s..], s..literal.len()));
    }
    out
}

/// Normalize whitespace and sort independent tokens into a deterministic canonical string
/// when they do not conflict, or return whitespace-normalized tokens.
/// Note: [`StyleCompiler`] deduplicates directly by the canonical [`StyleRecord`], which
/// guarantees `"a b"` and `"b a"` share the same `style_id` while preserving last-wins
/// override precedence when two classes touch the same property.
pub fn canonicalize_class_tokens(literal: &str) -> String {
    let mut toks: Vec<&str> = scan_class_tokens(literal)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    toks.sort_unstable();
    toks.dedup();
    toks.join(" ")
}

enum SplitToken<'a> {
    Valid { variant: VariantKind, body: &'a str },
    UnsupportedVariant { prefix: &'a str, body: &'a str },
    EmptyBody { prefix: &'a str },
}

fn split_token_for_class<'a>(tok: &'a str, allow_hover: bool) -> SplitToken<'a> {
    let bracket_pos = tok.find('[').unwrap_or(tok.len());
    let head_slice = &tok[..bracket_pos];
    let Some(colon) = head_slice.find(':') else {
        return SplitToken::Valid {
            variant: VariantKind::Base,
            body: tok,
        };
    };
    let prefix = &tok[..colon];
    let body = &tok[colon + 1..];
    if prefix.is_empty() {
        return SplitToken::UnsupportedVariant { prefix, body };
    }
    if body.is_empty() {
        let known_var =
            prefix == "focus" || prefix == "active" || (allow_hover && prefix == "hover");
        return if known_var {
            SplitToken::EmptyBody { prefix }
        } else {
            SplitToken::UnsupportedVariant { prefix, body }
        };
    }
    // Check for stacked variants like `focus:hover:bg-white` or `md:focus:bg-white`.
    let body_bracket = body.find('[').unwrap_or(body.len());
    if body[..body_bracket].contains(':') {
        let full_prefix_end = colon + 1 + body[..body_bracket].rfind(':').unwrap();
        return SplitToken::UnsupportedVariant {
            prefix: &tok[..full_prefix_end],
            body: &tok[full_prefix_end + 1..],
        };
    }

    match prefix {
        "focus" => SplitToken::Valid {
            variant: VariantKind::Focus,
            body,
        },
        "active" => SplitToken::Valid {
            variant: VariantKind::Active,
            body,
        },
        "hover" if allow_hover => SplitToken::Valid {
            variant: VariantKind::Hover,
            body,
        },
        _ => SplitToken::UnsupportedVariant { prefix, body },
    }
}

// ---------------------------------------------------------------------------
// Suggestion Engine for PUI501 & PUI503 (Damerau-Levenshtein + Prefix Distance)
// ---------------------------------------------------------------------------

const STATIC_UTILITY_VOCAB: &[&str] = &[
    "flex",
    "flex-row",
    "flex-col",
    "flex-wrap",
    "flex-nowrap",
    "flex-1",
    "grow",
    "grow-0",
    "shrink",
    "shrink-0",
    "absolute",
    "relative",
    "hidden",
    "overflow-hidden",
    "overflow-visible",
    "contain-strict",
    "layout-baked",
    "w-full",
    "h-full",
    "w-1/2",
    "h-1/2",
    "rounded",
    "rounded-none",
    "rounded-sm",
    "rounded-md",
    "rounded-lg",
    "rounded-xl",
    "rounded-full",
    "border",
    "border-0",
    "border-2",
    "border-4",
    "border-8",
    "font-bold",
    "font-normal",
    "font-mono",
    "tracking-wide",
    "cursor-default",
    "cursor-pointer",
    "cursor-text",
    "cursor-not-allowed",
    "text-wrap",
    "text-nowrap",
    "shadow",
    "shadow-none",
    "shadow-md",
    "shadow-lg",
    "justify-start",
    "justify-center",
    "justify-end",
    "justify-between",
    "justify-around",
    "items-start",
    "items-center",
    "items-end",
    "items-stretch",
    "text-left",
    "text-center",
    "text-right",
    "text-2xs",
    "text-xs",
    "text-sm",
    "text-base",
    "text-lg",
    "text-xl",
    "text-2xl",
    "text-4xl",
    "text-5xl",
    "bg-gradient-to-t",
    "bg-gradient-to-b",
    "bg-gradient-to-l",
    "bg-gradient-to-r",
    "origin-center",
    "origin-top",
    "origin-bottom",
    "origin-left",
    "origin-right",
    "origin-top-left",
    "origin-top-right",
    "origin-bottom-left",
    "origin-bottom-right",
    "transition",
    "transition-all",
    "transition-colors",
    "transition-opacity",
    "transition-transform",
    "ease-linear",
    "ease-in",
    "ease-out",
    "ease-in-out",
    "ease-spring",
    "ease-out-back",
];

const NUMERIC_PREFIXES: &[&str] = &[
    "p",
    "px",
    "py",
    "pt",
    "pr",
    "pb",
    "pl",
    "m",
    "mx",
    "my",
    "mt",
    "mr",
    "mb",
    "ml",
    "w",
    "h",
    "min-w",
    "min-h",
    "max-w",
    "max-h",
    "gap",
    "basis",
    "inset",
    "inset-x",
    "inset-y",
    "top",
    "right",
    "bottom",
    "left",
    "z",
    "opacity",
    "leading",
    "scale",
    "scale-x",
    "scale-y",
    "rotate",
    "translate-x",
    "translate-y",
    "duration",
    "delay",
];

const COLOR_PREFIXES: &[&str] = &["bg", "text", "border", "from", "via", "to"];

/// Optimal String Alignment (Damerau-Levenshtein) edit distance.
fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let m = ac.len();
    let n = bc.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let cols = n + 1;
    let mut dp = vec![0usize; (m + 1) * cols];
    for i in 0..=m {
        dp[i * cols] = i;
    }
    for (j, slot) in dp.iter_mut().enumerate().take(n + 1) {
        *slot = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(ac[i - 1] != bc[j - 1]);
            let mut best = (dp[(i - 1) * cols + j] + 1)
                .min(dp[i * cols + (j - 1)] + 1)
                .min(dp[(i - 1) * cols + (j - 1)] + cost);
            if i > 1 && j > 1 && ac[i - 1] == bc[j - 2] && ac[i - 2] == bc[j - 1] {
                best = best.min(dp[(i - 2) * cols + (j - 2)] + 1);
            }
            dp[i * cols + j] = best;
        }
    }
    dp[m * cols + n]
}

fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

fn is_valid_body_token(body: &str, theme: &ThemeConfig, baker: &AnimationBaker) -> bool {
    let dummy_span = 0..body.len();
    let mut tr = TransitionAcc::default();
    if parse_motion(body, &mut tr) {
        return true;
    }
    if let Some(anim_rest) = body.strip_prefix("animate-") {
        if let Some(loop_inner) = anim_rest
            .strip_prefix("loop-[")
            .and_then(|s| s.strip_suffix(']'))
        {
            return parse_time(loop_inner).is_some_and(|ms| ms > 0.0);
        }
        return baker.has_animation(anim_rest);
    }
    let mut acc = VariantAcc::default();
    parse_utility(body, &dummy_span, &mut acc, theme)
}

/// Compute the closest valid Tailwind utility suggestion for an invalid utility body.
pub fn suggest_closest_utility(body: &str, theme: &ThemeConfig) -> Option<String> {
    let baker = AnimationBaker::new(theme);
    suggest_closest_utility_with_baker(body, theme, &baker)
}

fn suggest_closest_utility_with_baker(
    body: &str,
    theme: &ThemeConfig,
    baker: &AnimationBaker,
) -> Option<String> {
    if body.is_empty() {
        return None;
    }

    // Fast exact structural fixups:
    // 1. Bare arbitrary-only 3D / bevel-w / perspective utilities missing `[...]`, e.g. `rotate-x-40` -> `rotate-x-[40]`.
    for &(prefix, _, allow_deg) in ARBITRARY_F32_PROPS {
        if let Some(val) = body.strip_prefix(prefix).and_then(|r| r.strip_prefix('-'))
            && !val.starts_with('[')
        {
            let bracketed = format!("{prefix}-[{val}]");
            if parse_arbitrary_f32(&format!("[{val}]"), allow_deg).is_some() {
                return Some(bracketed);
            }
        }
    }
    for prefix in ["perspective", "bevel-w"] {
        if let Some(val) = body.strip_prefix(prefix).and_then(|r| r.strip_prefix('-'))
            && !val.starts_with('[')
            && plain_num(val).is_some_and(|v| v > 0.0)
        {
            return Some(format!("{prefix}-[{val}]"));
        }
    }

    // 2. Bare color family missing shade, e.g. `bg-blue` -> `bg-blue-500`.
    for &cp in COLOR_PREFIXES {
        if let Some(rest) = body.strip_prefix(cp).and_then(|r| r.strip_prefix('-'))
            && PALETTE.iter().any(|(fam, _)| *fam == rest)
        {
            return Some(format!("{cp}-{rest}-500"));
        }
    }

    let mut candidates: Vec<String> = STATIC_UTILITY_VOCAB
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

    for anim_name in baker.known_animation_names() {
        candidates.push(format!("animate-{anim_name}"));
    }
    for face in &theme.font_faces {
        candidates.push(format!("font-{face}"));
    }

    // Representative numeric samples + user's trailing value if numeric.
    let user_tail = body.rsplit_once('-').map(|(_, t)| t).unwrap_or("");
    let mut sample_values = vec!["0", "1", "2", "4", "8", "50", "100", "150"];
    if !user_tail.is_empty() && !sample_values.contains(&user_tail) {
        sample_values.push(user_tail);
    }
    for &np in NUMERIC_PREFIXES {
        for &sv in &sample_values {
            let cand = format!("{np}-{sv}");
            if is_valid_body_token(&cand, theme, baker) {
                candidates.push(cand);
            }
        }
        for custom_sp in theme.spacing.keys() {
            candidates.push(format!("{np}-{custom_sp}"));
        }
    }

    // Include color candidates if the token starts near a color prefix or contains a palette/shade.
    let target_color_prefixes: Vec<&str> = if let Some((head, _)) = body.split_once('-') {
        let mut matched: Vec<&str> = COLOR_PREFIXES
            .iter()
            .copied()
            .filter(|cp| damerau_levenshtein(head, cp) <= 2)
            .collect();
        if matched.is_empty() {
            matched.push("bg");
        }
        matched
    } else {
        vec!["bg", "text"]
    };
    for cp in target_color_prefixes {
        for kw in ["white", "black", "transparent"] {
            candidates.push(format!("{cp}-{kw}"));
        }
        for custom_c in theme.colors.keys() {
            candidates.push(format!("{cp}-{custom_c}"));
        }
        for &(fam, _) in PALETTE {
            for shade in SHADES {
                candidates.push(format!("{cp}-{fam}-{shade}"));
            }
        }
    }

    let max_dist = (body.chars().count() / 2 + 1).clamp(2, 5);
    let mut best: Option<(usize, isize, usize, String)> = None;

    for cand in candidates {
        let dist = damerau_levenshtein(body, &cand);
        if dist == 0 || dist > max_dist {
            continue;
        }
        let prefix_bonus = common_prefix_len(body, &cand) as isize;
        let len_diff = body.len().abs_diff(cand.len());
        // Minimize `dist`, then maximize `prefix_bonus` (`-prefix_bonus`), then minimize `len_diff`.
        let key = (dist, -prefix_bonus, len_diff);
        let replace = match &best {
            None => true,
            Some((b_dist, b_neg_pref, b_len, b_str)) => {
                key < (*b_dist, *b_neg_pref, *b_len)
                    || (key == (*b_dist, *b_neg_pref, *b_len) && cand < *b_str)
            }
        };
        if replace {
            best = Some((key.0, key.1, key.2, cand));
        }
    }

    best.map(|(_, _, _, s)| s)
}

// ---------------------------------------------------------------------------
// Conditional Class Enumeration Types
// ---------------------------------------------------------------------------

/// One segment of a conditional `class` expression (`ternary` or `cx(...)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassSegment {
    /// Unconditional literal segment, e.g. `"flex items-center"`.
    Static(String),
    /// Boolean guard segment, e.g. `cond && "bg-indigo-500"` (enumerates `[false => "", true => lit]`).
    Optional(String),
    /// Multi-way branch segment, e.g. `cond ? "a" : "b"` (enumerates each branch in order).
    Branches(Vec<String>),
}

impl ClassSegment {
    fn choices(&self) -> Vec<&str> {
        match self {
            Self::Static(s) => vec![s.as_str()],
            Self::Optional(s) => vec!["", s.as_str()],
            Self::Branches(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

/// One enumerated combination of a conditional `class` expression and its compiled `style_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumeratedClassCombination {
    /// Selected choice index per input segment (row-major Cartesian order).
    pub choice_indices: Vec<usize>,
    /// Merged class string for this combination.
    pub combined_literal: String,
    /// Assigned `style_id` in the `DCST` table, or [`STYLE_ID_NONE`] (`-1`) if empty.
    pub style_id: i32,
}

// ---------------------------------------------------------------------------
// CompiledStyles & StyleCompiler (StyleTableBuilder)
// ---------------------------------------------------------------------------

/// Output of batch style table compilation (`compileClasses` in `tailwind.ts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledStyles {
    /// Deduplicated `StyleRecord`s (`style_id` = index into `records`).
    pub records: Vec<StyleRecord>,
    /// Baked keyframe timelines (`anim_id` = index into `anims`).
    pub anims: Vec<AnimTimeline>,
    /// Raw class literal -> `style_id` (`0..records.len()`).
    pub ids: BTreeMap<String, u16>,
    /// Encoded `DCST` v2 `styles.bin` bytes.
    pub bin: Vec<u8>,
    /// Sorted list of font slots referenced by any record (always includes [`DEFAULT_FONT_SLOT`]).
    pub used_font_slots: Vec<u32>,
}

/// Incremental Tailwind subset compiler and `DCST` style table builder.
#[derive(Clone, Debug)]
pub struct StyleCompiler {
    theme: ThemeConfig,
    baker: AnimationBaker,
    records: Vec<StyleRecord>,
    by_record: BTreeMap<StyleRecord, u16>,
    ids: BTreeMap<String, u16>,
    used_font_slots: BTreeSet<u32>,
}

/// Alias for [`StyleCompiler`] for callers building a style table incrementally.
pub type StyleTableBuilder = StyleCompiler;

impl Default for StyleCompiler {
    fn default() -> Self {
        Self::new()
    }
}

impl StyleCompiler {
    /// Create a compiler with the default Tailwind v3 palette, spacing, font ramp, and animations.
    pub fn new() -> Self {
        Self::from_unchecked_theme(ThemeConfig::default())
    }

    /// Create a compiler configured with a custom [`ThemeConfig`].
    pub fn with_theme(theme: ThemeConfig) -> Result<Self, String> {
        theme.validate()?;
        Ok(Self::from_unchecked_theme(theme))
    }

    fn from_unchecked_theme(theme: ThemeConfig) -> Self {
        let baker = AnimationBaker::new(&theme);
        let mut used_font_slots = BTreeSet::new();
        used_font_slots.insert(DEFAULT_FONT_SLOT);
        Self {
            theme,
            baker,
            records: Vec::new(),
            by_record: BTreeMap::new(),
            ids: BTreeMap::new(),
            used_font_slots,
        }
    }

    pub fn theme(&self) -> &ThemeConfig {
        &self.theme
    }

    pub fn records(&self) -> &[StyleRecord] {
        &self.records
    }

    pub fn animations(&self) -> &[AnimTimeline] {
        self.baker.timelines()
    }

    pub fn literal_ids(&self) -> &BTreeMap<String, u16> {
        &self.ids
    }

    pub fn used_font_slots(&self) -> Vec<u32> {
        self.used_font_slots.iter().copied().collect()
    }

    /// Parse a single class literal strictly (as inside a JSX `class="..."` attribute).
    ///
    /// Returns structured `PUI501` / `PUI503` diagnostics for every unsupported variant,
    /// unknown utility, or violated constraint (`rounded-full`, `bevel-*` + `rounded*`, etc.).
    pub fn parse_class_literal(
        &mut self,
        literal: &str,
    ) -> Result<StyleRecord, Vec<StyleDiagnostic>> {
        let tokens = scan_class_tokens(literal);
        if tokens.is_empty() {
            return Ok(StyleRecord::default());
        }

        let cp = self.baker.checkpoint();
        let mut base_acc = VariantAcc::default();
        let mut focus_acc = VariantAcc::default();
        let mut active_acc = VariantAcc::default();
        let mut hover_acc = VariantAcc::default();
        let mut tr = TransitionAcc::default();
        let mut anim = AnimAcc::default();
        let mut saw_motion = false;
        let mut diagnostics = Vec::new();

        for (tok, span) in &tokens {
            match split_token_for_class(tok, self.theme.pointer) {
                SplitToken::UnsupportedVariant { prefix, body } => {
                    let suggestion = if prefix == "hover"
                        && is_valid_body_token(body, &self.theme, &self.baker)
                    {
                        Some(format!("active:{body}"))
                    } else if is_valid_body_token(body, &self.theme, &self.baker) {
                        Some(body.to_owned())
                    } else {
                        suggest_closest_utility_with_baker(body, &self.theme, &self.baker)
                    };
                    let msg = if prefix == "hover" {
                        format!(
                            "variant `hover:` is not supported on targets without `input.pointer` in `{tok}`; use `focus:` or `active:`"
                        )
                    } else {
                        format!(
                            "unsupported variant `{prefix}:` in `{tok}`; only `focus:` and `active:` are supported"
                        )
                    };
                    diagnostics.push(StyleDiagnostic::error(
                        StyleDiagnosticCode::Pui501,
                        *tok,
                        span.clone(),
                        msg,
                        suggestion,
                    ));
                }
                SplitToken::EmptyBody { prefix } => {
                    diagnostics.push(StyleDiagnostic::error(
                        StyleDiagnosticCode::Pui503,
                        *tok,
                        span.clone(),
                        format!("variant `{prefix}:` is missing a utility class name"),
                        None,
                    ));
                }
                SplitToken::Valid { variant, body } => {
                    if variant == VariantKind::Base && parse_motion(body, &mut tr) {
                        saw_motion = true;
                        continue;
                    }
                    if variant == VariantKind::Base {
                        match parse_animation(body, span, &mut anim, &mut self.baker) {
                            AnimTokenResult::Parsed => continue,
                            AnimTokenResult::HardError(err_msg) => {
                                diagnostics.push(StyleDiagnostic::error(
                                    StyleDiagnosticCode::Pui503,
                                    *tok,
                                    span.clone(),
                                    err_msg,
                                    None,
                                ));
                                continue;
                            }
                            AnimTokenResult::NotAnim => {}
                        }
                    } else if parse_motion(body, &mut TransitionAcc::default())
                        || body.starts_with("animate-")
                    {
                        let v_str = match variant {
                            VariantKind::Focus => "focus",
                            VariantKind::Active => "active",
                            VariantKind::Hover => "hover",
                            VariantKind::Base => "base",
                        };
                        let suggestion = is_valid_body_token(body, &self.theme, &self.baker)
                            .then(|| body.to_owned());
                        diagnostics.push(StyleDiagnostic::error(
                            StyleDiagnosticCode::Pui501,
                            *tok,
                            span.clone(),
                            format!(
                                "variant `{v_str}:` cannot wrap transition or animation utility `{body}`"
                            ),
                            suggestion,
                        ));
                        continue;
                    }

                    let target_acc = match variant {
                        VariantKind::Base => &mut base_acc,
                        VariantKind::Focus => &mut focus_acc,
                        VariantKind::Active => &mut active_acc,
                        VariantKind::Hover => &mut hover_acc,
                    };
                    if !parse_utility(body, span, target_acc, &self.theme) {
                        let body_sug =
                            suggest_closest_utility_with_baker(body, &self.theme, &self.baker);
                        let suggestion = body_sug.map(|s| match variant {
                            VariantKind::Base => s,
                            VariantKind::Focus => format!("focus:{s}"),
                            VariantKind::Active => format!("active:{s}"),
                            VariantKind::Hover => format!("hover:{s}"),
                        });
                        diagnostics.push(StyleDiagnostic::error(
                            StyleDiagnosticCode::Pui503,
                            *tok,
                            span.clone(),
                            format!("unknown class name `{tok}`"),
                            suggestion,
                        ));
                    }
                }
            }
        }

        if !diagnostics.is_empty() {
            self.baker.restore(cp);
            return Err(diagnostics);
        }

        // Literal-level validation: `bevel-*` cannot combine with `rounded*`.
        let bevel_span = base_acc
            .bevel_span
            .clone()
            .or_else(|| focus_acc.bevel_span.clone())
            .or_else(|| active_acc.bevel_span.clone())
            .or_else(|| hover_acc.bevel_span.clone());
        let rounded_span = base_acc
            .rounded_span
            .clone()
            .or_else(|| focus_acc.rounded_span.clone())
            .or_else(|| active_acc.rounded_span.clone())
            .or_else(|| hover_acc.rounded_span.clone());
        if let (Some(b_span), Some(_)) = (bevel_span, rounded_span) {
            diagnostics.push(StyleDiagnostic::error(
                StyleDiagnosticCode::Pui503,
                &literal[b_span.clone()],
                b_span,
                "`bevel-*` is square-only and cannot combine with `rounded*` in the same class literal",
                None,
            ));
        }

        // Resolve pseudo-utilities per variant (font slot, tracking-wide, rounded-full).
        let base_size_px = base_acc.size_px;
        let base_bold = base_acc.bold;
        let base_mono = base_acc.mono;
        let base_face = base_acc.face.clone();
        let base_pinned_w = base_acc.pinned_w;
        let base_pinned_h = base_acc.pinned_h;

        for v in [
            &mut base_acc,
            &mut focus_acc,
            &mut active_acc,
            &mut hover_acc,
        ] {
            let eff_px = v.size_px.or(base_size_px).unwrap_or(16);
            let eff_bold = v.bold.or(base_bold).unwrap_or(false);
            let eff_mono = v.mono.or(base_mono).unwrap_or(false);
            let eff_face = v.face.as_deref().or(base_face.as_deref());

            if v.size_px.is_some() || v.bold.is_some() || v.mono.is_some() || v.face.is_some() {
                match font_slot_for(eff_px, eff_bold, eff_mono, eff_face, &self.theme.font_slots) {
                    Ok(slot) => v.decls.push((prop::FONT_SLOT, slot)),
                    Err(msg) => {
                        let f_span = v.font_span.clone().unwrap_or(0..literal.len());
                        diagnostics.push(StyleDiagnostic::error(
                            StyleDiagnosticCode::Pui503,
                            &literal[f_span.clone()],
                            f_span,
                            msg,
                            None,
                        ));
                    }
                }
            }
            if v.tracking_wide {
                v.decls
                    .push((prop::TRACKING, f32_bits_f64(0.025 * f64::from(eff_px))));
            }
            if let Some(rf_span) = &v.rounded_full {
                let w = v.pinned_w.or(base_pinned_w);
                let h = v.pinned_h.or(base_pinned_h);
                match (w, h) {
                    (Some(w_px), Some(h_px)) => {
                        v.decls
                            .push((prop::RADIUS, f32_bits_f64(w_px.min(h_px) / 2.0)));
                    }
                    _ => {
                        diagnostics.push(StyleDiagnostic::error(
                            StyleDiagnosticCode::Pui503,
                            &literal[rf_span.clone()],
                            rf_span.clone(),
                            "`rounded-full` needs build-time known size — add `w-N` and `h-N` to the same class literal",
                            None,
                        ));
                    }
                }
            }
        }

        if anim.loop_frames > 0 && anim.ids.is_empty() {
            let l_span = anim.loop_span.unwrap_or(0..literal.len());
            diagnostics.push(StyleDiagnostic::error(
                StyleDiagnosticCode::Pui503,
                &literal[l_span.clone()],
                l_span,
                "`animate-loop-[..]` needs an `animate-<name>` in the same class literal",
                None,
            ));
        }

        if !diagnostics.is_empty() {
            self.baker.restore(cp);
            return Err(diagnostics);
        }

        let transition = saw_motion.then(|| StyleTransition {
            mask: tr.mask.unwrap_or(TRANSITION_MASK_ALL),
            dur_ms: tr.dur_ms.unwrap_or(150),
            delay_ms: tr.delay_ms.unwrap_or(0),
            easing: tr.easing.unwrap_or(Easing::EaseInOut as u8),
        });
        let animation = (!anim.ids.is_empty()).then_some(StyleAnimation {
            anims: anim.ids,
            loop_frames: anim.loop_frames,
        });

        Ok(StyleRecord {
            base: dedupe_props(base_acc.decls),
            focus: dedupe_props(focus_acc.decls),
            active: dedupe_props(active_acc.decls),
            hover: dedupe_props(hover_acc.decls),
            transition,
            animation,
        })
    }

    /// Compile and intern a class literal into this table, returning its `style_id`
    /// (`0..N`, or [`STYLE_ID_NONE`] `-1` for an empty literal).
    ///
    /// Identical canonical [`StyleRecord`]s (e.g. `"flex items-center"` and
    /// `"items-center flex"`) deduplicate to the exact same `style_id`.
    pub fn compile_class_literal(&mut self, literal: &str) -> Result<i32, Vec<StyleDiagnostic>> {
        if let Some(&existing_id) = self.ids.get(literal) {
            return Ok(i32::from(existing_id));
        }
        let rec = self.parse_class_literal(literal)?;
        if rec.is_empty() {
            return Ok(STYLE_ID_NONE);
        }
        let id = self.intern_record(rec)?;
        self.ids.insert(literal.to_owned(), id);
        Ok(i32::from(id))
    }

    /// Intern an already-built [`StyleRecord`], returning its deduplicated `u16` `style_id`.
    pub fn intern_record(&mut self, rec: StyleRecord) -> Result<u16, Vec<StyleDiagnostic>> {
        if let Some(&id) = self.by_record.get(&rec) {
            return Ok(id);
        }
        if self.records.len() >= 0xffff {
            return Err(vec![StyleDiagnostic::error(
                StyleDiagnosticCode::Pui502,
                "",
                0..0,
                "style table exceeded maximum of 65535 unique style records",
                None,
            )]);
        }
        for v in [&rec.base, &rec.focus, &rec.active, &rec.hover] {
            for p in v {
                if p.prop == prop::FONT_SLOT {
                    self.used_font_slots.insert(p.value);
                }
            }
        }
        let id = self.records.len() as u16;
        self.by_record.insert(rec.clone(), id);
        self.records.push(rec);
        Ok(id)
    }

    /// Enumerate all combinations of a conditional `class` expression (`ternary` or `cx(...)`),
    /// enforcing the 256-combination limit (`PUI502`) and returning each combination's `style_id`.
    pub fn enumerate_conditional_segments(
        &mut self,
        segments: &[ClassSegment],
    ) -> Result<Vec<EnumeratedClassCombination>, Vec<StyleDiagnostic>> {
        if segments.is_empty() {
            return Ok(vec![EnumeratedClassCombination {
                choice_indices: Vec::new(),
                combined_literal: String::new(),
                style_id: STYLE_ID_NONE,
            }]);
        }

        let choice_lists: Vec<Vec<&str>> = segments.iter().map(ClassSegment::choices).collect();
        if choice_lists.iter().any(Vec::is_empty) {
            return Ok(Vec::new());
        }

        let mut total: usize = 1;
        let mut overflowed = false;
        for list in &choice_lists {
            match total.checked_mul(list.len()) {
                Some(prod) if prod <= MAX_CONDITIONAL_COMBINATIONS => total = prod,
                Some(prod) => {
                    total = prod;
                    overflowed = true;
                }
                None => {
                    total = usize::MAX;
                    overflowed = true;
                    break;
                }
            }
        }

        if overflowed || total > MAX_CONDITIONAL_COMBINATIONS {
            let count_desc = if total == usize::MAX {
                format!(">{MAX_CONDITIONAL_COMBINATIONS}")
            } else {
                total.to_string()
            };
            return Err(vec![StyleDiagnostic::error(
                StyleDiagnosticCode::Pui502,
                "",
                0..0,
                format!(
                    "conditional `class` expression expands to {count_desc} combinations (maximum is {MAX_CONDITIONAL_COMBINATIONS}); move dynamic properties to `style`"
                ),
                None,
            )]);
        }

        let mut results = Vec::with_capacity(total);
        let mut indices = vec![0usize; choice_lists.len()];
        for _ in 0..total {
            let mut parts = Vec::with_capacity(choice_lists.len());
            for (seg_idx, &choice_idx) in indices.iter().enumerate() {
                let piece = choice_lists[seg_idx][choice_idx].trim();
                if !piece.is_empty() {
                    parts.push(piece);
                }
            }
            let combined = parts.join(" ");
            let style_id = self.compile_class_literal(&combined)?;
            results.push(EnumeratedClassCombination {
                choice_indices: indices.clone(),
                combined_literal: combined,
                style_id,
            });

            // Advance odometer in row-major order (last index fastest).
            for pos in (0..indices.len()).rev() {
                indices[pos] += 1;
                if indices[pos] < choice_lists[pos].len() {
                    break;
                }
                indices[pos] = 0;
            }
        }

        Ok(results)
    }

    /// Convenience helper for enumerating a Cartesian matrix of `&[&[&str]]` segment choices
    /// (e.g. `cx("base", cond1 && "a", cond2 ? "b" : "c")`) into their `style_id`s.
    pub fn enumerate_class_matrix(
        &mut self,
        choice_sets: &[&[&str]],
    ) -> Result<Vec<i32>, Vec<StyleDiagnostic>> {
        let segments: Vec<ClassSegment> = choice_sets
            .iter()
            .map(|choices| {
                ClassSegment::Branches(choices.iter().map(|s| (*s).to_owned()).collect())
            })
            .collect();
        self.enumerate_conditional_segments(&segments)
            .map(|combos| combos.into_iter().map(|c| c.style_id).collect())
    }

    /// Convenience helper for enumerating flat ternary branches (`cond ? "a" : "b"`),
    /// enforcing `PUI502` (`<= 256` branches) and returning one `style_id` per branch.
    pub fn enumerate_class_branches(
        &mut self,
        branches: &[&str],
    ) -> Result<Vec<i32>, Vec<StyleDiagnostic>> {
        if branches.len() > MAX_CONDITIONAL_COMBINATIONS {
            return Err(vec![StyleDiagnostic::error(
                StyleDiagnosticCode::Pui502,
                "",
                0..0,
                format!(
                    "conditional `class` expression has {} branches (maximum is {MAX_CONDITIONAL_COMBINATIONS}); move dynamic properties to `style`",
                    branches.len()
                ),
                None,
            )]);
        }
        let mut out = Vec::with_capacity(branches.len());
        for &b in branches {
            out.push(self.compile_class_literal(b)?);
        }
        Ok(out)
    }

    /// PocketJS candidate-literal mode (`tailwind.ts` `parseClassLiteral`):
    /// returns `Ok(None)` when `literal` is ordinary prose (contains any unknown token or
    /// non-variant colon), `Ok(Some(rec))` when every token parses, and `Err(diag)` only
    /// on PocketJS loud rules (`hover:` without `pointer` when all tokens are otherwise
    /// valid, `rounded-full` without `w-N h-N`, `bevel-*` + `rounded*`, `animate-loop-[..]`
    /// without `animate-*`, or unbound font slot).
    pub fn try_parse_candidate(
        &mut self,
        literal: &str,
    ) -> Result<Option<StyleRecord>, StyleDiagnostic> {
        let tokens = scan_class_tokens(literal);
        if tokens.is_empty() {
            return Ok(None);
        }
        // Check if every token parses when `hover:` is tentatively permitted, matching `tailwind.ts`.
        let mut probe_theme = self.theme.clone();
        probe_theme.pointer = true;
        let mut probe_compiler = Self {
            theme: probe_theme,
            baker: self.baker.clone(),
            records: Vec::new(),
            by_record: BTreeMap::new(),
            ids: BTreeMap::new(),
            used_font_slots: BTreeSet::new(),
        };

        // First verify no token failed basic utility/variant recognition.
        for (tok, span) in &tokens {
            let SplitToken::Valid { variant, body } = split_token_for_class(tok, true) else {
                return Ok(None);
            };
            if variant == VariantKind::Base {
                if parse_motion(body, &mut TransitionAcc::default()) {
                    continue;
                }
                match parse_animation(
                    body,
                    span,
                    &mut AnimAcc::default(),
                    &mut probe_compiler.baker,
                ) {
                    AnimTokenResult::Parsed => continue,
                    AnimTokenResult::HardError(msg) => {
                        return Err(StyleDiagnostic::error(
                            StyleDiagnosticCode::Pui503,
                            *tok,
                            span.clone(),
                            msg,
                            None,
                        ));
                    }
                    AnimTokenResult::NotAnim => {}
                }
            }
            if !parse_utility(body, span, &mut VariantAcc::default(), &self.theme) {
                return Ok(None);
            }
        }

        // Every token IS a valid utility! Now run strict `parse_class_literal` with real `self.theme.pointer`
        // so `hover:` (when `!pointer`), `rounded-full`, `bevel`+`rounded`, etc. surface as loud errors.
        match self.parse_class_literal(literal) {
            Ok(rec) => {
                if rec.base.is_empty()
                    && rec.focus.is_empty()
                    && rec.active.is_empty()
                    && rec.hover.is_empty()
                    && rec.transition.is_none()
                    && rec.animation.is_none()
                {
                    Ok(None)
                } else {
                    Ok(Some(rec))
                }
            }
            Err(mut diags) => Err(diags.remove(0)),
        }
    }

    /// Encode all accumulated style records and baked animation timelines into `DCST` v2 bytes.
    pub fn encode_table(&self) -> Result<Vec<u8>, StyleTableError> {
        encode_style_table(&self.records, self.baker.timelines())
    }

    /// Finish compilation and return [`CompiledStyles`].
    pub fn finish(self) -> Result<CompiledStyles, StyleTableError> {
        let bin = self.encode_table()?;
        let anims = self.baker.timelines().to_vec();
        Ok(CompiledStyles {
            records: self.records,
            anims,
            ids: self.ids,
            bin,
            used_font_slots: self.used_font_slots.into_iter().collect(),
        })
    }
}

// ---------------------------------------------------------------------------
// Standalone Convenience Functions (`tailwind.ts` API surface)
// ---------------------------------------------------------------------------

/// Parse a single class literal with default theme settings, returning structured `PUI5xx` diagnostics on error.
pub fn parse_class_literal(literal: &str) -> Result<StyleRecord, Vec<StyleDiagnostic>> {
    let mut compiler = StyleCompiler::new();
    compiler.parse_class_literal(literal)
}

/// Compile an iterable of candidate string literals (ignoring non-class prose strings,
/// deduplicating identical records, and encoding `DCST` v2 bytes), matching PocketJS `compileClasses`.
pub fn compile_classes<'a, I>(literals: I) -> Result<CompiledStyles, StyleDiagnostic>
where
    I: IntoIterator<Item = &'a str>,
{
    compile_classes_with_theme(literals, ThemeConfig::default())
}

/// Compile candidate string literals with a custom [`ThemeConfig`].
pub fn compile_classes_with_theme<'a, I>(
    literals: I,
    theme: ThemeConfig,
) -> Result<CompiledStyles, StyleDiagnostic>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut compiler = StyleCompiler::with_theme(theme)
        .map_err(|msg| StyleDiagnostic::error(StyleDiagnosticCode::Pui503, "", 0..0, msg, None))?;

    for lit in literals {
        if compiler.ids.contains_key(lit) {
            continue;
        }
        if let Some(rec) = compiler.try_parse_candidate(lit)? {
            let id = compiler.intern_record(rec).map_err(|mut v| v.remove(0))?;
            compiler.ids.insert(lit.to_owned(), id);
        }
    }

    compiler.finish().map_err(|e| {
        StyleDiagnostic::error(StyleDiagnosticCode::Pui503, "", 0..0, e.to_string(), None)
    })
}

/// Return the unsupported utility tokens of `literal` in source order (PocketJS `unknownUtilities`).
///
/// Tokens rejected only by loud rules (`hover:`, `rounded-full` without size, `animate-loop-[0s]`)
/// are recognized utilities and therefore omitted from the unknown list.
pub fn unknown_utilities(literal: &str) -> Vec<String> {
    unknown_utilities_with_theme(literal, &ThemeConfig::default())
}

/// Return unsupported utility tokens of `literal` under `theme`.
pub fn unknown_utilities_with_theme(literal: &str, theme: &ThemeConfig) -> Vec<String> {
    let mut baker = AnimationBaker::new(theme);
    let mut unknown = Vec::new();
    for (tok, span) in scan_class_tokens(literal) {
        let known = match split_token_for_class(tok, true) {
            SplitToken::Valid { variant, body } => {
                let motion_or_anim = variant == VariantKind::Base
                    && (parse_motion(body, &mut TransitionAcc::default())
                        || !matches!(
                            parse_animation(body, &span, &mut AnimAcc::default(), &mut baker),
                            AnimTokenResult::NotAnim
                        ));
                motion_or_anim || parse_utility(body, &span, &mut VariantAcc::default(), theme)
            }
            SplitToken::UnsupportedVariant { .. } | SplitToken::EmptyBody { .. } => false,
        };
        if !known {
            unknown.push(tok.to_owned());
        }
    }
    unknown
}

/// Match `/^(?:(?:focus|active|hover):)?-?[a-z][a-z0-9]*(?:-(?:[a-z0-9.%/]+|\[[^\]\s]+\]))*$/`.
fn has_utility_shape(mut tok: &str) -> bool {
    for prefix in ["focus:", "active:", "hover:"] {
        if let Some(rest) = tok.strip_prefix(prefix) {
            tok = rest;
            break;
        }
    }
    if let Some(rest) = tok.strip_prefix('-') {
        tok = rest;
    }
    let bytes = tok.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_lowercase() || bytes[i].is_ascii_digit()) {
        i += 1;
    }
    while i < bytes.len() {
        if bytes[i] != b'-' {
            return false;
        }
        i += 1;
        if i >= bytes.len() {
            return false;
        }
        if bytes[i] == b'[' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b']' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i == start || i >= bytes.len() || bytes[i] != b']' {
                return false;
            }
            i += 1;
        } else {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_lowercase()
                    || bytes[i].is_ascii_digit()
                    || matches!(bytes[i], b'.' | b'%' | b'/'))
            {
                i += 1;
            }
            if i == start {
                return false;
            }
        }
    }
    true
}

/// For a literal NOT in a `class` attribute that did not compile: returns the unsupported
/// tokens when the literal still looks like a class string with a typo, else `None`
/// (PocketJS `suspectClassLiteral`).
pub fn suspect_class_literal(literal: &str) -> Option<Vec<String>> {
    let tokens = scan_class_tokens(literal);
    if tokens.len() < 2 || !tokens.iter().all(|(t, _)| has_utility_shape(t)) {
        return None;
    }
    let unknown = unknown_utilities(literal);
    if !unknown.is_empty() && (tokens.len() - unknown.len()) > unknown.len() {
        Some(unknown)
    } else {
        None
    }
}
