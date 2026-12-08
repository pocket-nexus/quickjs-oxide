//! `DCST` v2 binary style table encoder, decoder, summary, and inspector.
//!
//! Produces output byte-for-byte identical to `encodeStyleTable(records, anims)`
//! in PocketJS `contracts/spec/spec.ts`.

use std::collections::BTreeSet;
use std::fmt;

use super::spec::{
    ANIM_BEZIER_EXTRA_SIZE, ANIM_ENTRY_HEADER_SIZE, ANIM_SEGMENT_SIZE, AnimSegment, AnimTimeline,
    AnimTrack, DEFAULT_FONT_SLOT, Easing, STYLE_HAS_ANIMATION, STYLE_HAS_TRANSITION,
    STYLE_HEADER_SIZE, STYLE_MAGIC, STYLE_PROP_RECORD_SIZE, STYLE_TRANSITION_SIZE,
    STYLE_VARIANT_ACTIVE, STYLE_VARIANT_BASE, STYLE_VARIANT_FOCUS, STYLE_VARIANT_HOVER,
    STYLE_VERSION, StyleAnimation, StyleProp, StyleRecord, StyleTransition, bits_f32, f32_bits,
    is_animatable, prop,
};

/// Errors produced when encoding or decoding a `DCST` binary style table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StyleTableError {
    TooManyStyles(usize),
    TooManyAnimations(usize),
    InvalidAnimationRefs {
        style_index: usize,
        count: usize,
    },
    BadAnimationId {
        style_index: usize,
        anim_id: u16,
        anim_count: usize,
    },
    TooManyVariantProps {
        style_index: usize,
        variant: &'static str,
        count: usize,
    },
    TooManyAnimationTracks {
        anim_index: usize,
        count: usize,
    },
    InvalidSegmentCount {
        anim_index: usize,
        track_index: usize,
        count: usize,
    },
    MissingCubicBezierParams {
        anim_index: usize,
        track_index: usize,
        segment_index: usize,
    },
    Truncated,
    BadMagic(u32),
    UnsupportedVersion(u16),
    NonAnimatableTrackProp {
        anim_index: usize,
        prop_id: u8,
    },
    TrailingBytes(usize),
}

impl fmt::Display for StyleTableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyStyles(n) => write!(f, "styles.bin: too many styles ({n} > 65535)"),
            Self::TooManyAnimations(n) => {
                write!(f, "styles.bin: too many animations ({n} > 65535)")
            }
            Self::InvalidAnimationRefs { style_index, count } => write!(
                f,
                "styles.bin: style #{style_index} animation block needs 1..=255 anim refs (got {count})"
            ),
            Self::BadAnimationId {
                style_index,
                anim_id,
                anim_count,
            } => write!(
                f,
                "styles.bin: style #{style_index} references bad anim id {anim_id} (anim_count={anim_count})"
            ),
            Self::TooManyVariantProps {
                style_index,
                variant,
                count,
            } => write!(
                f,
                "styles.bin: style #{style_index} `{variant}` has >255 props ({count})"
            ),
            Self::TooManyAnimationTracks { anim_index, count } => write!(
                f,
                "styles.bin: animation #{anim_index} has >255 tracks ({count})"
            ),
            Self::InvalidSegmentCount {
                anim_index,
                track_index,
                count,
            } => write!(
                f,
                "styles.bin: animation #{anim_index} track #{track_index} needs 1..=255 segments (got {count})"
            ),
            Self::MissingCubicBezierParams {
                anim_index,
                track_index,
                segment_index,
            } => write!(
                f,
                "styles.bin: CubicBezier segment without params (anim #{anim_index}, track #{track_index}, seg #{segment_index})"
            ),
            Self::Truncated => f.write_str("styles.bin: truncated buffer"),
            Self::BadMagic(m) => write!(
                f,
                "styles.bin: bad magic 0x{m:08x} (expected 0x{STYLE_MAGIC:08x})"
            ),
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "styles.bin: unsupported version {v} (expected {STYLE_VERSION})"
                )
            }
            Self::NonAnimatableTrackProp {
                anim_index,
                prop_id,
            } => write!(
                f,
                "styles.bin: animation #{anim_index} targets non-animatable prop {prop_id}"
            ),
            Self::TrailingBytes(rem) => write!(f, "styles.bin: {rem} unexpected trailing bytes"),
        }
    }
}

impl std::error::Error for StyleTableError {}

#[inline]
fn segment_byte_size(seg: &AnimSegment) -> usize {
    ANIM_SEGMENT_SIZE
        + if seg.easing == Easing::CubicBezier as u8 {
            ANIM_BEZIER_EXTRA_SIZE
        } else {
            0
        }
}

/// Encode `styles` and baked `anims` into `DCST` v2 `styles.bin` bytes.
///
/// Exact byte-for-byte match with PocketJS `encodeStyleTable(styles, anims)`.
pub fn encode_style_table(
    styles: &[StyleRecord],
    anims: &[AnimTimeline],
) -> Result<Vec<u8>, StyleTableError> {
    if styles.len() > 0xffff {
        return Err(StyleTableError::TooManyStyles(styles.len()));
    }
    if anims.len() > 0xffff {
        return Err(StyleTableError::TooManyAnimations(anims.len()));
    }

    let mut size = STYLE_HEADER_SIZE;
    for (idx, s) in styles.iter().enumerate() {
        size += 1; // flags
        if s.transition.is_some() {
            size += STYLE_TRANSITION_SIZE;
        }
        if let Some(anim) = &s.animation {
            if anim.anims.is_empty() || anim.anims.len() > 0xff {
                return Err(StyleTableError::InvalidAnimationRefs {
                    style_index: idx,
                    count: anim.anims.len(),
                });
            }
            for &id in &anim.anims {
                if usize::from(id) >= anims.len() {
                    return Err(StyleTableError::BadAnimationId {
                        style_index: idx,
                        anim_id: id,
                        anim_count: anims.len(),
                    });
                }
            }
            size += 3 + anim.anims.len() * 2;
        }
        for (v_name, v_props) in [
            ("base", &s.base),
            ("focus", &s.focus),
            ("active", &s.active),
            ("hover", &s.hover),
        ] {
            if v_props.is_empty() {
                continue;
            }
            if v_props.len() > 0xff {
                return Err(StyleTableError::TooManyVariantProps {
                    style_index: idx,
                    variant: v_name,
                    count: v_props.len(),
                });
            }
            size += 1 + v_props.len() * STYLE_PROP_RECORD_SIZE;
        }
    }

    for (a_idx, a) in anims.iter().enumerate() {
        if a.tracks.len() > 0xff {
            return Err(StyleTableError::TooManyAnimationTracks {
                anim_index: a_idx,
                count: a.tracks.len(),
            });
        }
        size += ANIM_ENTRY_HEADER_SIZE;
        for (t_idx, t) in a.tracks.iter().enumerate() {
            if t.segments.is_empty() || t.segments.len() > 0xff {
                return Err(StyleTableError::InvalidSegmentCount {
                    anim_index: a_idx,
                    track_index: t_idx,
                    count: t.segments.len(),
                });
            }
            size += 2;
            for (s_idx, seg) in t.segments.iter().enumerate() {
                if seg.easing == Easing::CubicBezier as u8 && seg.bezier.is_none() {
                    return Err(StyleTableError::MissingCubicBezierParams {
                        anim_index: a_idx,
                        track_index: t_idx,
                        segment_index: s_idx,
                    });
                }
                size += segment_byte_size(seg);
            }
        }
    }

    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&STYLE_MAGIC.to_le_bytes());
    out.extend_from_slice(&STYLE_VERSION.to_le_bytes());
    out.extend_from_slice(&(styles.len() as u16).to_le_bytes());
    out.extend_from_slice(&(anims.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved

    for s in styles {
        let mut flags = 0u8;
        if !s.base.is_empty() {
            flags |= STYLE_VARIANT_BASE;
        }
        if !s.focus.is_empty() {
            flags |= STYLE_VARIANT_FOCUS;
        }
        if !s.active.is_empty() {
            flags |= STYLE_VARIANT_ACTIVE;
        }
        if !s.hover.is_empty() {
            flags |= STYLE_VARIANT_HOVER;
        }
        if s.transition.is_some() {
            flags |= STYLE_HAS_TRANSITION;
        }
        if s.animation.is_some() {
            flags |= STYLE_HAS_ANIMATION;
        }
        out.push(flags);

        if let Some(tr) = &s.transition {
            out.extend_from_slice(&tr.mask.to_le_bytes());
            out.extend_from_slice(&tr.dur_ms.to_le_bytes());
            out.extend_from_slice(&tr.delay_ms.to_le_bytes());
            out.push(tr.easing);
            out.extend_from_slice(&[0u8; 3]); // reserved
        }

        if let Some(anim) = &s.animation {
            out.push(anim.anims.len() as u8);
            out.extend_from_slice(&anim.loop_frames.to_le_bytes());
            for &id in &anim.anims {
                out.extend_from_slice(&id.to_le_bytes());
            }
        }

        for v_props in [&s.base, &s.focus, &s.active, &s.hover] {
            if v_props.is_empty() {
                continue;
            }
            out.push(v_props.len() as u8);
            for p in v_props {
                out.push(p.prop);
                out.push(0); // reserved
                out.extend_from_slice(&p.value.to_le_bytes());
            }
        }
    }

    for a in anims {
        out.extend_from_slice(&a.delay_frames.to_le_bytes());
        out.extend_from_slice(&a.period_frames.to_le_bytes());
        out.extend_from_slice(&a.iterations.to_le_bytes());
        out.push(a.fill);
        out.push(a.tracks.len() as u8);
        for t in &a.tracks {
            out.push(t.prop);
            out.push(t.segments.len() as u8);
            for seg in &t.segments {
                out.extend_from_slice(&seg.t0.to_le_bytes());
                out.extend_from_slice(&seg.t1.to_le_bytes());
                out.extend_from_slice(&seg.from.to_le_bytes());
                out.extend_from_slice(&seg.to.to_le_bytes());
                out.push(seg.easing);
                out.push(0); // reserved
                if seg.easing == Easing::CubicBezier as u8
                    && let Some(bz) = seg.bezier
                {
                    for c in bz {
                        out.extend_from_slice(&f32_bits(c).to_le_bytes());
                    }
                }
            }
        }
    }

    debug_assert_eq!(out.len(), size);
    Ok(out)
}

/// Decoded `DCST` v2 table (`styles` + `anims`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedStyleTable {
    pub styles: Vec<StyleRecord>,
    pub anims: Vec<AnimTimeline>,
}

/// Summary and byte-level inspection metrics of a `DCST` v2 style table (`qjsc ui inspect`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleTableSummary {
    pub magic: u32,
    pub version: u16,
    pub total_bytes: usize,
    pub header_bytes: usize,
    pub styles_bytes: usize,
    pub anims_bytes: usize,
    pub record_count: usize,
    pub base_variant_count: usize,
    pub focus_variant_count: usize,
    pub active_variant_count: usize,
    pub hover_variant_count: usize,
    pub transition_count: usize,
    pub animated_record_count: usize,
    pub base_prop_count: usize,
    pub focus_prop_count: usize,
    pub active_prop_count: usize,
    pub hover_prop_count: usize,
    pub total_prop_count: usize,
    pub animation_count: usize,
    pub total_track_count: usize,
    pub total_segment_count: usize,
    pub used_font_slots: Vec<u32>,
}

impl fmt::Display for StyleTableSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "DCST v{} style table: {} bytes (header {}B, records {}B, animations {}B)",
            self.version, self.total_bytes, self.header_bytes, self.styles_bytes, self.anims_bytes
        )?;
        writeln!(
            f,
            "  records: {} (base={}, focus={}, active={}, hover={}, transitions={}, animated={})",
            self.record_count,
            self.base_variant_count,
            self.focus_variant_count,
            self.active_variant_count,
            self.hover_variant_count,
            self.transition_count,
            self.animated_record_count
        )?;
        writeln!(
            f,
            "  props: {} total (base={}, focus={}, active={}, hover={})",
            self.total_prop_count,
            self.base_prop_count,
            self.focus_prop_count,
            self.active_prop_count,
            self.hover_prop_count
        )?;
        writeln!(
            f,
            "  animations: {} timelines, {} tracks, {} segments",
            self.animation_count, self.total_track_count, self.total_segment_count
        )?;
        write!(f, "  font slots: {:?}", self.used_font_slots)
    }
}

#[inline]
fn rd_u8(bytes: &[u8], off: &mut usize) -> Result<u8, StyleTableError> {
    let b = *bytes.get(*off).ok_or(StyleTableError::Truncated)?;
    *off += 1;
    Ok(b)
}

#[inline]
fn rd_u16(bytes: &[u8], off: &mut usize) -> Result<u16, StyleTableError> {
    let s = bytes
        .get(*off..*off + 2)
        .ok_or(StyleTableError::Truncated)?;
    *off += 2;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn rd_u32(bytes: &[u8], off: &mut usize) -> Result<u32, StyleTableError> {
    let s = bytes
        .get(*off..*off + 4)
        .ok_or(StyleTableError::Truncated)?;
    *off += 4;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn decode_with_offsets(bytes: &[u8]) -> Result<(DecodedStyleTable, usize), StyleTableError> {
    let mut o = 0usize;
    let magic = rd_u32(bytes, &mut o)?;
    if magic != STYLE_MAGIC {
        return Err(StyleTableError::BadMagic(magic));
    }
    let version = rd_u16(bytes, &mut o)?;
    if version != STYLE_VERSION {
        return Err(StyleTableError::UnsupportedVersion(version));
    }
    let style_count = usize::from(rd_u16(bytes, &mut o)?);
    let anim_count = usize::from(rd_u16(bytes, &mut o)?);
    let _reserved = rd_u16(bytes, &mut o)?;

    let mut styles = Vec::with_capacity(style_count);
    for s_idx in 0..style_count {
        let flags = rd_u8(bytes, &mut o)?;
        let mut rec = StyleRecord::default();

        if (flags & STYLE_HAS_TRANSITION) != 0 {
            let mask = rd_u32(bytes, &mut o)?;
            let dur_ms = rd_u16(bytes, &mut o)?;
            let delay_ms = rd_u16(bytes, &mut o)?;
            let easing = rd_u8(bytes, &mut o)?;
            // skip 3 reserved bytes
            if bytes.get(o..o + 3).is_none() {
                return Err(StyleTableError::Truncated);
            }
            o += 3;
            rec.transition = Some(StyleTransition {
                mask,
                dur_ms,
                delay_ms,
                easing,
            });
        }

        if (flags & STYLE_HAS_ANIMATION) != 0 {
            let n = usize::from(rd_u8(bytes, &mut o)?);
            if n == 0 {
                return Err(StyleTableError::InvalidAnimationRefs {
                    style_index: s_idx,
                    count: 0,
                });
            }
            let loop_frames = rd_u16(bytes, &mut o)?;
            let mut ids = Vec::with_capacity(n);
            for _ in 0..n {
                let id = rd_u16(bytes, &mut o)?;
                if usize::from(id) >= anim_count {
                    return Err(StyleTableError::BadAnimationId {
                        style_index: s_idx,
                        anim_id: id,
                        anim_count,
                    });
                }
                ids.push(id);
            }
            rec.animation = Some(StyleAnimation {
                anims: ids,
                loop_frames,
            });
        }

        for (bit, target) in [
            (STYLE_VARIANT_BASE, &mut rec.base),
            (STYLE_VARIANT_FOCUS, &mut rec.focus),
            (STYLE_VARIANT_ACTIVE, &mut rec.active),
            (STYLE_VARIANT_HOVER, &mut rec.hover),
        ] {
            if (flags & bit) == 0 {
                continue;
            }
            let prop_count = usize::from(rd_u8(bytes, &mut o)?);
            let mut props = Vec::with_capacity(prop_count);
            for _ in 0..prop_count {
                let prop_id = rd_u8(bytes, &mut o)?;
                let _rsv = rd_u8(bytes, &mut o)?;
                let value = rd_u32(bytes, &mut o)?;
                props.push(StyleProp {
                    prop: prop_id,
                    value,
                });
            }
            *target = props;
        }

        styles.push(rec);
    }

    let styles_end = o;
    let mut anims = Vec::with_capacity(anim_count);
    for a_idx in 0..anim_count {
        let delay_frames = rd_u16(bytes, &mut o)?;
        let period_frames = rd_u16(bytes, &mut o)?;
        let iterations = rd_u16(bytes, &mut o)?;
        let fill = rd_u8(bytes, &mut o)?;
        let track_count = usize::from(rd_u8(bytes, &mut o)?);
        let mut tracks = Vec::with_capacity(track_count);
        for t_idx in 0..track_count {
            let prop_id = rd_u8(bytes, &mut o)?;
            let seg_count = usize::from(rd_u8(bytes, &mut o)?);
            if seg_count == 0 {
                return Err(StyleTableError::InvalidSegmentCount {
                    anim_index: a_idx,
                    track_index: t_idx,
                    count: 0,
                });
            }
            if !is_animatable(prop_id) {
                return Err(StyleTableError::NonAnimatableTrackProp {
                    anim_index: a_idx,
                    prop_id,
                });
            }
            let mut segments = Vec::with_capacity(seg_count);
            for _ in 0..seg_count {
                let t0 = rd_u16(bytes, &mut o)?;
                let t1 = rd_u16(bytes, &mut o)?;
                let from = rd_u32(bytes, &mut o)?;
                let to = rd_u32(bytes, &mut o)?;
                let easing = rd_u8(bytes, &mut o)?;
                let _rsv = rd_u8(bytes, &mut o)?;
                let bezier = if easing == Easing::CubicBezier as u8 {
                    Some([
                        bits_f32(rd_u32(bytes, &mut o)?),
                        bits_f32(rd_u32(bytes, &mut o)?),
                        bits_f32(rd_u32(bytes, &mut o)?),
                        bits_f32(rd_u32(bytes, &mut o)?),
                    ])
                } else {
                    None
                };
                segments.push(AnimSegment {
                    t0,
                    t1,
                    from,
                    to,
                    easing,
                    bezier,
                });
            }
            tracks.push(AnimTrack {
                prop: prop_id,
                segments,
            });
        }
        anims.push(AnimTimeline {
            delay_frames,
            period_frames,
            iterations,
            fill,
            tracks,
        });
    }

    if o != bytes.len() {
        return Err(StyleTableError::TrailingBytes(bytes.len() - o));
    }

    Ok((DecodedStyleTable { styles, anims }, styles_end))
}

/// Decode `DCST` v2 `styles.bin` bytes back into records and baked timelines.
pub fn decode_style_table(bytes: &[u8]) -> Result<DecodedStyleTable, StyleTableError> {
    decode_with_offsets(bytes).map(|(decoded, _)| decoded)
}

/// Decode `DCST` v2 `styles.bin` bytes and compute summary statistics.
pub fn decode_style_table_summary(bytes: &[u8]) -> Result<StyleTableSummary, StyleTableError> {
    let (decoded, styles_end) = decode_with_offsets(bytes)?;
    let styles_bytes = styles_end - STYLE_HEADER_SIZE;
    let anims_bytes = bytes.len() - styles_end;

    let mut base_variant_count = 0usize;
    let mut focus_variant_count = 0usize;
    let mut active_variant_count = 0usize;
    let mut hover_variant_count = 0usize;
    let mut transition_count = 0usize;
    let mut animated_record_count = 0usize;
    let mut base_prop_count = 0usize;
    let mut focus_prop_count = 0usize;
    let mut active_prop_count = 0usize;
    let mut hover_prop_count = 0usize;
    let mut font_slots = BTreeSet::new();
    font_slots.insert(DEFAULT_FONT_SLOT);

    for rec in &decoded.styles {
        if !rec.base.is_empty() {
            base_variant_count += 1;
            base_prop_count += rec.base.len();
        }
        if !rec.focus.is_empty() {
            focus_variant_count += 1;
            focus_prop_count += rec.focus.len();
        }
        if !rec.active.is_empty() {
            active_variant_count += 1;
            active_prop_count += rec.active.len();
        }
        if !rec.hover.is_empty() {
            hover_variant_count += 1;
            hover_prop_count += rec.hover.len();
        }
        if rec.transition.is_some() {
            transition_count += 1;
        }
        if rec.animation.is_some() {
            animated_record_count += 1;
        }
        for v in [&rec.base, &rec.focus, &rec.active, &rec.hover] {
            for p in v {
                if p.prop == prop::FONT_SLOT {
                    font_slots.insert(p.value);
                }
            }
        }
    }

    let total_prop_count =
        base_prop_count + focus_prop_count + active_prop_count + hover_prop_count;
    let mut total_track_count = 0usize;
    let mut total_segment_count = 0usize;
    for tl in &decoded.anims {
        total_track_count += tl.tracks.len();
        for tr in &tl.tracks {
            total_segment_count += tr.segments.len();
        }
    }

    Ok(StyleTableSummary {
        magic: STYLE_MAGIC,
        version: STYLE_VERSION,
        total_bytes: bytes.len(),
        header_bytes: STYLE_HEADER_SIZE,
        styles_bytes,
        anims_bytes,
        record_count: decoded.styles.len(),
        base_variant_count,
        focus_variant_count,
        active_variant_count,
        hover_variant_count,
        transition_count,
        animated_record_count,
        base_prop_count,
        focus_prop_count,
        active_prop_count,
        hover_prop_count,
        total_prop_count,
        animation_count: decoded.anims.len(),
        total_track_count,
        total_segment_count,
        used_font_slots: font_slots.into_iter().collect(),
    })
}

/// Inspect a `DCST` v2 binary table (`qjsc ui inspect`) and return its structured summary.
#[inline]
pub fn inspect_style_table(bytes: &[u8]) -> Result<StyleTableSummary, StyleTableError> {
    decode_style_table_summary(bytes)
}
