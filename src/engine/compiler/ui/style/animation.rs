//! Keyframe animation baker and compile-time `ThemeConfig` support.
//!
//! Mirrors PocketJS `framework/compiler/animation.ts` byte-for-byte, while
//! encapsulating state inside [`AnimationBaker`] / [`ThemeConfig`] rather than
//! mutable module globals so parallel builds stay heritable and deterministic.

use std::collections::{BTreeMap, BTreeSet};

use super::spec::{
    ANIM_FILL_BACKWARDS, ANIM_FILL_FORWARDS, AnimSegment, AnimTimeline, AnimTrack,
    AppFontSlotBinding, Easing, abgr, f32_bits_f64, is_animatable, js_math_round, palette_color,
    parse_hex_color, parse_rgb_fn_color, prop,
};

/// Keyframe property value (`string` or `number` in `theme.ts`).
#[derive(Clone, Debug, PartialEq)]
pub enum KeyframeValue {
    Str(String),
    Num(f64),
}

impl From<&str> for KeyframeValue {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

impl From<String> for KeyframeValue {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}

impl From<f64> for KeyframeValue {
    fn from(v: f64) -> Self {
        Self::Num(v)
    }
}

impl From<i32> for KeyframeValue {
    fn from(v: i32) -> Self {
        Self::Num(f64::from(v))
    }
}

/// Property map for one keyframe stop (insertion-ordered list of `(prop_name, value)`).
pub type KeyframeProps = Vec<(String, KeyframeValue)>;

/// Keyframe stop list for one `@keyframes` rule (e.g. `("from", ...), ("75%,100%", ...)`).
pub type Keyframes = Vec<(String, KeyframeProps)>;

/// Animation shorthand definition (`theme.animation[name]`).
#[derive(Clone, Debug, PartialEq)]
pub enum AnimationDef {
    /// CSS shorthand string, e.g. `"spin 1s linear infinite"`.
    Shorthand(String),
    /// Shorthand string with an optional whole-choreography loop period (`{ value, loop }`).
    WithLoop {
        value: String,
        loop_period: Option<KeyframeValue>,
    },
}

/// Resolved animation reference on a `StyleRecord` (`animate-<name>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAnimation {
    pub anims: Vec<u16>,
    pub loop_frames: u16,
}

/// Application theme configuration (`defineTheme({ ... })` in `theme.ts`).
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeConfig {
    /// Custom colors (`"brand"` or `"brand-500"`) mapped to `u32` ABGR.
    pub colors: BTreeMap<String, u32>,
    /// Custom spacing overrides (`"header" -> 44.0`, `"18" -> 72.0`) in logical pixels.
    pub spacing: BTreeMap<String, f64>,
    /// Application font slot bindings (`slot` in `24..64`).
    pub font_slots: Vec<AppFontSlotBinding>,
    /// Custom named font faces (`font-<face>`).
    pub font_faces: BTreeSet<String>,
    /// Custom `@keyframes` rules (merged on top of Tailwind built-ins `spin`, `ping`, `pulse`, `bounce`).
    pub keyframes: BTreeMap<String, Keyframes>,
    /// Custom `animate-<name>` shorthands (merged on top of Tailwind built-ins).
    pub animations: BTreeMap<String, AnimationDef>,
    /// Realm tick rate in Hz (`1..=240`, default `60`).
    pub tick_hz: u32,
    /// Whether the target has `input.pointer` (`true` compiles `hover:` instead of `PUI501`).
    pub pointer: bool,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            colors: BTreeMap::new(),
            spacing: BTreeMap::new(),
            font_slots: Vec::new(),
            font_faces: BTreeSet::new(),
            keyframes: BTreeMap::new(),
            animations: BTreeMap::new(),
            tick_hz: 60,
            pointer: false,
        }
    }
}

impl ThemeConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate `tick_hz` (`1..=240`) and `font_slots` (`24..64`).
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=240).contains(&self.tick_hz) {
            return Err(format!(
                "tick rate must be an integer from 1 through 240, got {}",
                self.tick_hz
            ));
        }
        for slot in &self.font_slots {
            slot.validate()?;
        }
        Ok(())
    }

    /// Add a custom color by name and ABGR value.
    #[must_use]
    pub fn with_color_abgr(mut self, name: impl Into<String>, color: u32) -> Self {
        self.colors.insert(name.into(), color);
        self
    }

    /// Add a custom color by name and hex/rgb/palette string (`#3b82f6`, `rgb(...)`, `indigo-500`).
    pub fn insert_color(&mut self, name: impl Into<String>, value: &str) -> Result<(), String> {
        let c = parse_theme_color_str(value, &self.colors)?;
        self.colors.insert(name.into(), c);
        Ok(())
    }

    /// Add or override a spacing key in pixels.
    #[must_use]
    pub fn with_spacing(mut self, key: impl Into<String>, px: f64) -> Self {
        self.spacing.insert(key.into(), px);
        self
    }

    /// Bind an application font slot (`24..64`).
    #[must_use]
    pub fn with_font_slot(mut self, binding: AppFontSlotBinding) -> Self {
        if binding.face != "regular" && binding.face != "bold" && binding.face != "mono" {
            self.font_faces.insert(binding.face.clone());
        }
        self.font_slots.push(binding);
        self
    }

    /// Register a named font face (`font-<face>`).
    #[must_use]
    pub fn with_font_face(mut self, face: impl Into<String>) -> Self {
        self.font_faces.insert(face.into());
        self
    }

    /// Add a `@keyframes` definition.
    #[must_use]
    pub fn with_keyframes(mut self, name: impl Into<String>, frames: Keyframes) -> Self {
        self.keyframes.insert(name.into(), frames);
        self
    }

    /// Add an `animate-<name>` shorthand definition.
    #[must_use]
    pub fn with_animation(mut self, name: impl Into<String>, shorthand: impl Into<String>) -> Self {
        self.animations
            .insert(name.into(), AnimationDef::Shorthand(shorthand.into()));
        self
    }

    /// Add an `animate-<name>` definition with a whole-choreography loop period.
    #[must_use]
    pub fn with_animation_loop(
        mut self,
        name: impl Into<String>,
        shorthand: impl Into<String>,
        loop_period: impl Into<KeyframeValue>,
    ) -> Self {
        self.animations.insert(
            name.into(),
            AnimationDef::WithLoop {
                value: shorthand.into(),
                loop_period: Some(loop_period.into()),
            },
        );
        self
    }

    /// Set the target animation tick rate in Hz (`1..=240`).
    #[must_use]
    pub fn with_tick_hz(mut self, tick_hz: u32) -> Self {
        self.tick_hz = tick_hz;
        self
    }

    /// Enable or disable `input.pointer` (`hover:` variant support).
    #[must_use]
    pub fn with_pointer(mut self, pointer: bool) -> Self {
        self.pointer = pointer;
        self
    }

    /// Evaluate a TypeScript `theme.ts` module/script using `quickjs-oxide` at compile time
    /// (`defineTheme({ colors, spacing, fontSlots, fontFaces, keyframes, animation, tickHz, pointer })`).
    pub fn from_theme_ts(source: &str) -> Result<Self, String> {
        use crate::engine::api::core::{CompileOptions, Runtime};

        let runtime = Runtime::new();
        let ctx = runtime.context();
        let define_fn = ctx
            .eval("(t) => { globalThis.__pui_theme = t; return t; }")
            .map_err(|e| format!("theme init failed: {e}"))?;
        ctx.define_module("perceus-ui", vec![("defineTheme".to_owned(), define_fn)])
            .map_err(|e| format!("theme module setup failed: {e}"))?;

        let opts = CompileOptions::new("theme.ts").typescript();
        let module = ctx
            .compile_module_bytes_with_options(source.as_bytes(), &opts)
            .map_err(|e| format!("theme.ts compile error: {e}"))?;
        ctx.execute_module(&module)
            .map_err(|e| format!("theme.ts evaluation error: {e}"))?;
        while runtime
            .run_pending_job()
            .map_err(|e| format!("theme.ts job error: {e}"))?
            .executed()
        {}

        // Normalize the captured theme object in JS into an array-based descriptor we can read cleanly.
        let extract_script = r#"
            (() => {
                const t = globalThis.__pui_theme;
                if (!t || typeof t !== "object") {
                    throw new Error("theme.ts must call defineTheme({ ... })");
                }
                const colors = [];
                if (t.colors && typeof t.colors === "object") {
                    for (const [k, v] of Object.entries(t.colors)) {
                        if (v && typeof v === "object") {
                            for (const [shade, sv] of Object.entries(v)) {
                                colors.push([`${k}-${shade}`, sv]);
                            }
                        } else {
                            colors.push([k, v]);
                        }
                    }
                }
                const spacing = [];
                if (t.spacing && typeof t.spacing === "object") {
                    for (const [k, v] of Object.entries(t.spacing)) {
                        spacing.push([k, typeof v === "string" && v.endsWith("px") ? parseFloat(v) : Number(v)]);
                    }
                }
                const slotsSrc = t.fontSlots ?? (t.fonts && t.fonts.slots) ?? [];
                const facesSrc = t.fontFaces ?? (t.fonts && t.fonts.faces) ?? [];
                const keyframes = [];
                if (t.keyframes && typeof t.keyframes === "object") {
                    for (const [name, stops] of Object.entries(t.keyframes)) {
                        const stopArr = [];
                        for (const [sel, props] of Object.entries(stops)) {
                            const propArr = [];
                            for (const [pk, pv] of Object.entries(props)) {
                                propArr.push([pk, pv]);
                            }
                            stopArr.push([sel, propArr]);
                        }
                        keyframes.push([name, stopArr]);
                    }
                }
                const animation = [];
                if (t.animation && typeof t.animation === "object") {
                    for (const [name, def] of Object.entries(t.animation)) {
                        animation.push([name, def]);
                    }
                }
                return JSON.stringify({
                    colors,
                    spacing,
                    fontSlots: slotsSrc,
                    fontFaces: Array.isArray(facesSrc) ? facesSrc : Object.keys(facesSrc),
                    keyframes,
                    animation,
                    tickHz: t.tickHz ?? 60,
                    pointer: Boolean(t.pointer),
                });
            })()
        "#;
        let json_text: String = ctx
            .eval_as(extract_script)
            .map_err(|e| format!("theme.ts extraction error: {e}"))?;
        parse_normalized_theme_json(&json_text)
    }
}

fn parse_theme_color_str(v: &str, existing: &BTreeMap<String, u32>) -> Result<u32, String> {
    let trimmed = v.trim();
    if let Some(c) = existing.get(trimmed).copied() {
        return Ok(c);
    }
    if let Some(c) = parse_hex_color(trimmed)
        .or_else(|| parse_rgb_fn_color(trimmed))
        .or_else(|| palette_color(trimmed))
    {
        return Ok(c);
    }
    Err(format!("invalid theme color `{v}`"))
}

// Minimal recursive JSON value reader for `ThemeConfig::from_theme_ts` (pure safe Rust, zero deps).
#[derive(Debug)]
enum MiniJson {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<MiniJson>),
    Obj(Vec<(String, MiniJson)>),
}

impl MiniJson {
    fn get(&self, key: &str) -> Option<&MiniJson> {
        let Self::Obj(entries) = self else {
            return None;
        };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn as_str(&self) -> Option<&str> {
        if let Self::Str(s) = self {
            Some(s)
        } else {
            None
        }
    }

    fn as_f64(&self) -> Option<f64> {
        if let Self::Num(n) = self {
            Some(*n)
        } else {
            None
        }
    }

    fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(b) = self {
            Some(*b)
        } else {
            None
        }
    }

    fn as_arr(&self) -> Option<&[MiniJson]> {
        if let Self::Arr(a) = self {
            Some(a)
        } else {
            None
        }
    }
}

struct JsonReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonReader<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self) -> Result<MiniJson, String> {
        self.skip_ws();
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err("unexpected end of theme JSON".to_owned());
        };
        match b {
            b'n' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Ok(MiniJson::Null)
                } else {
                    Err("invalid null in theme JSON".to_owned())
                }
            }
            b't' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Ok(MiniJson::Bool(true))
                } else {
                    Err("invalid true in theme JSON".to_owned())
                }
            }
            b'f' => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Ok(MiniJson::Bool(false))
                } else {
                    Err("invalid false in theme JSON".to_owned())
                }
            }
            b'"' => self.parse_string().map(MiniJson::Str),
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                let mut items = Vec::new();
                if self.bytes.get(self.pos) == Some(&b']') {
                    self.pos += 1;
                    return Ok(MiniJson::Arr(items));
                }
                loop {
                    items.push(self.parse_value()?);
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(&b',') => self.pos += 1,
                        Some(&b']') => {
                            self.pos += 1;
                            return Ok(MiniJson::Arr(items));
                        }
                        _ => return Err("expected `,` or `]` in theme JSON".to_owned()),
                    }
                }
            }
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                let mut entries = Vec::new();
                if self.bytes.get(self.pos) == Some(&b'}') {
                    self.pos += 1;
                    return Ok(MiniJson::Obj(entries));
                }
                loop {
                    self.skip_ws();
                    let key = self.parse_string()?;
                    self.skip_ws();
                    if self.bytes.get(self.pos) != Some(&b':') {
                        return Err("expected `:` in theme JSON".to_owned());
                    }
                    self.pos += 1;
                    let val = self.parse_value()?;
                    entries.push((key, val));
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(&b',') => self.pos += 1,
                        Some(&b'}') => {
                            self.pos += 1;
                            return Ok(MiniJson::Obj(entries));
                        }
                        _ => return Err("expected `,` or `}` in theme JSON".to_owned()),
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                if b == b'-' {
                    self.pos += 1;
                }
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                    )
                {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| "invalid number UTF-8 in theme JSON".to_owned())?;
                let n: f64 = s
                    .parse()
                    .map_err(|_| format!("invalid number `{s}` in theme JSON"))?;
                Ok(MiniJson::Num(n))
            }
            _ => Err(format!("unexpected byte `{}` in theme JSON", b as char)),
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("expected string in theme JSON".to_owned());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self
                        .bytes
                        .get(self.pos)
                        .ok_or_else(|| "unterminated escape in theme JSON".to_owned())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self
                                .bytes
                                .get(self.pos..self.pos + 4)
                                .ok_or_else(|| "truncated \\u escape in theme JSON".to_owned())?;
                            self.pos += 4;
                            let s = std::str::from_utf8(hex)
                                .map_err(|_| "bad \\u escape in theme JSON".to_owned())?;
                            let code = u32::from_str_radix(s, 16)
                                .map_err(|_| "bad \\u hex in theme JSON".to_owned())?;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => return Err("unsupported escape in theme JSON".to_owned()),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    while self.pos < self.bytes.len()
                        && self.bytes[self.pos] != b'"'
                        && self.bytes[self.pos] != b'\\'
                    {
                        self.pos += 1;
                    }
                    let chunk = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| "invalid UTF-8 in theme JSON string".to_owned())?;
                    out.push_str(chunk);
                }
            }
        }
        Err("unterminated string in theme JSON".to_owned())
    }
}

fn json_to_kf_val(v: &MiniJson, field: &str) -> Result<KeyframeValue, String> {
    match v {
        MiniJson::Str(s) => Ok(KeyframeValue::Str(s.clone())),
        MiniJson::Num(n) => Ok(KeyframeValue::Num(*n)),
        _ => Err(format!("{field} must be a string or number")),
    }
}

fn parse_normalized_theme_json(json_text: &str) -> Result<ThemeConfig, String> {
    let mut reader = JsonReader {
        bytes: json_text.as_bytes(),
        pos: 0,
    };
    let root = reader.parse_value()?;
    let mut theme = ThemeConfig::default();

    if let Some(colors) = root.get("colors").and_then(MiniJson::as_arr) {
        for pair in colors {
            let arr = pair.as_arr().ok_or("bad color pair")?;
            let key = arr
                .first()
                .and_then(MiniJson::as_str)
                .ok_or("bad color key")?;
            match arr.get(1) {
                Some(MiniJson::Num(n)) => {
                    theme.colors.insert(key.to_owned(), (*n as i64) as u32);
                }
                Some(MiniJson::Str(s)) => {
                    theme.insert_color(key.to_owned(), s)?;
                }
                _ => return Err(format!("invalid color value for `{key}`")),
            }
        }
    }

    if let Some(spacing) = root.get("spacing").and_then(MiniJson::as_arr) {
        for pair in spacing {
            let arr = pair.as_arr().ok_or("bad spacing pair")?;
            let key = arr
                .first()
                .and_then(MiniJson::as_str)
                .ok_or("bad spacing key")?;
            let px = arr
                .get(1)
                .and_then(MiniJson::as_f64)
                .ok_or_else(|| format!("invalid spacing value for `{key}`"))?;
            theme.spacing.insert(key.to_owned(), px);
        }
    }

    if let Some(faces) = root.get("fontFaces").and_then(MiniJson::as_arr) {
        for f in faces {
            if let Some(name) = f.as_str() {
                theme.font_faces.insert(name.to_owned());
            }
        }
    }

    if let Some(slots) = root.get("fontSlots").and_then(MiniJson::as_arr) {
        for s in slots {
            let slot_num = s
                .get("slot")
                .and_then(MiniJson::as_f64)
                .ok_or("fontSlot entry missing numeric `slot`")? as u32;
            let px = s
                .get("px")
                .and_then(MiniJson::as_f64)
                .ok_or("fontSlot entry missing numeric `px`")? as u32;
            let face = s
                .get("face")
                .and_then(MiniJson::as_str)
                .ok_or("fontSlot entry missing `face`")?
                .to_owned();
            let line_height = match s.get("lineHeight") {
                Some(MiniJson::Num(n)) => Some(*n as u32),
                Some(MiniJson::Null) | None => None,
                _ => return Err("fontSlot `lineHeight` must be a number".to_owned()),
            };
            let binding = AppFontSlotBinding {
                slot: slot_num,
                px,
                face,
                line_height,
            };
            binding.validate()?;
            theme = theme.with_font_slot(binding);
        }
    }

    if let Some(kfs) = root.get("keyframes").and_then(MiniJson::as_arr) {
        for pair in kfs {
            let arr = pair.as_arr().ok_or("bad keyframes pair")?;
            let name = arr
                .first()
                .and_then(MiniJson::as_str)
                .ok_or("bad keyframes name")?;
            let stops_arr = arr
                .get(1)
                .and_then(MiniJson::as_arr)
                .ok_or("bad keyframes stops")?;
            let mut frames = Vec::with_capacity(stops_arr.len());
            for stop in stops_arr {
                let s_arr = stop.as_arr().ok_or("bad keyframe stop")?;
                let sel = s_arr
                    .first()
                    .and_then(MiniJson::as_str)
                    .ok_or("bad keyframe selector")?;
                let props_arr = s_arr
                    .get(1)
                    .and_then(MiniJson::as_arr)
                    .ok_or("bad keyframe props")?;
                let mut props = Vec::with_capacity(props_arr.len());
                for p in props_arr {
                    let p_arr = p.as_arr().ok_or("bad keyframe prop")?;
                    let pk = p_arr
                        .first()
                        .and_then(MiniJson::as_str)
                        .ok_or("bad keyframe prop name")?;
                    let pv =
                        json_to_kf_val(p_arr.get(1).ok_or("missing keyframe prop value")?, pk)?;
                    props.push((pk.to_owned(), pv));
                }
                frames.push((sel.to_owned(), props));
            }
            theme.keyframes.insert(name.to_owned(), frames);
        }
    }

    if let Some(anims) = root.get("animation").and_then(MiniJson::as_arr) {
        for pair in anims {
            let arr = pair.as_arr().ok_or("bad animation pair")?;
            let name = arr
                .first()
                .and_then(MiniJson::as_str)
                .ok_or("bad animation name")?;
            match arr.get(1) {
                Some(MiniJson::Str(s)) => {
                    theme
                        .animations
                        .insert(name.to_owned(), AnimationDef::Shorthand(s.clone()));
                }
                Some(obj @ MiniJson::Obj(_)) => {
                    let val = obj
                        .get("value")
                        .and_then(MiniJson::as_str)
                        .ok_or_else(|| format!("animation `{name}` missing `value`"))?
                        .to_owned();
                    let loop_period = match obj.get("loop") {
                        Some(MiniJson::Null) | None => None,
                        Some(other) => Some(json_to_kf_val(other, "animation.loop")?),
                    };
                    theme.animations.insert(
                        name.to_owned(),
                        AnimationDef::WithLoop {
                            value: val,
                            loop_period,
                        },
                    );
                }
                _ => return Err(format!("invalid animation definition `{name}`")),
            }
        }
    }

    if let Some(hz) = root.get("tickHz").and_then(MiniJson::as_f64) {
        if hz.fract() != 0.0 || !(1.0..=240.0).contains(&hz) {
            return Err(format!(
                "tick rate must be an integer from 1 through 240, got {hz}"
            ));
        }
        theme.tick_hz = hz as u32;
    }
    if let Some(pointer) = root.get("pointer").and_then(MiniJson::as_bool) {
        theme.pointer = pointer;
    }
    theme.validate()?;
    Ok(theme)
}

// ---------------------------------------------------------------------------
// Built-in Tailwind Keyframes & Animations (animation.ts)
// ---------------------------------------------------------------------------

fn builtin_keyframes() -> BTreeMap<String, Keyframes> {
    let mut m = BTreeMap::new();
    m.insert(
        "spin".to_owned(),
        vec![
            (
                "from".to_owned(),
                vec![("transform".to_owned(), KeyframeValue::from("rotate(0deg)"))],
            ),
            (
                "to".to_owned(),
                vec![(
                    "transform".to_owned(),
                    KeyframeValue::from("rotate(360deg)"),
                )],
            ),
        ],
    );
    m.insert(
        "ping".to_owned(),
        vec![
            (
                "0%".to_owned(),
                vec![
                    ("transform".to_owned(), KeyframeValue::from("scale(1)")),
                    ("opacity".to_owned(), KeyframeValue::Num(1.0)),
                ],
            ),
            (
                "75%,100%".to_owned(),
                vec![
                    ("transform".to_owned(), KeyframeValue::from("scale(2)")),
                    ("opacity".to_owned(), KeyframeValue::Num(0.0)),
                ],
            ),
        ],
    );
    m.insert(
        "pulse".to_owned(),
        vec![
            (
                "0%,100%".to_owned(),
                vec![("opacity".to_owned(), KeyframeValue::Num(1.0))],
            ),
            (
                "50%".to_owned(),
                vec![("opacity".to_owned(), KeyframeValue::Num(0.5))],
            ),
        ],
    );
    m.insert(
        "bounce".to_owned(),
        vec![
            (
                "0%,100%".to_owned(),
                vec![(
                    "transform".to_owned(),
                    KeyframeValue::from("translateY(-6px)"),
                )],
            ),
            (
                "50%".to_owned(),
                vec![(
                    "transform".to_owned(),
                    KeyframeValue::from("translateY(0px)"),
                )],
            ),
        ],
    );
    m
}

fn builtin_animations() -> BTreeMap<String, AnimationDef> {
    let mut m = BTreeMap::new();
    m.insert(
        "spin".to_owned(),
        AnimationDef::Shorthand("spin 1s linear infinite".to_owned()),
    );
    m.insert(
        "ping".to_owned(),
        AnimationDef::Shorthand("ping 1s cubic-bezier(0, 0, 0.2, 1) infinite".to_owned()),
    );
    m.insert(
        "pulse".to_owned(),
        AnimationDef::Shorthand("pulse 2s cubic-bezier(0.4, 0, 0.6, 1) infinite".to_owned()),
    );
    m.insert(
        "bounce".to_owned(),
        AnimationDef::Shorthand("bounce 1s ease-in-out infinite".to_owned()),
    );
    m
}

// ---------------------------------------------------------------------------
// Animation Baker State & Parsing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct AnimationBaker {
    keyframes: BTreeMap<String, Keyframes>,
    animations: BTreeMap<String, AnimationDef>,
    colors: BTreeMap<String, u32>,
    tick_hz: u32,
    baked: Vec<AnimTimeline>,
    resolved: BTreeMap<String, Option<ResolvedAnimation>>,
}

#[derive(Clone, Debug)]
pub(crate) struct BakerCheckpoint {
    baked_len: usize,
    resolved: BTreeMap<String, Option<ResolvedAnimation>>,
}

impl AnimationBaker {
    pub(crate) fn new(theme: &ThemeConfig) -> Self {
        let mut keyframes = builtin_keyframes();
        for (k, v) in &theme.keyframes {
            keyframes.insert(k.clone(), v.clone());
        }
        let mut animations = builtin_animations();
        for (k, v) in &theme.animations {
            animations.insert(k.clone(), v.clone());
        }
        Self {
            keyframes,
            animations,
            colors: theme.colors.clone(),
            tick_hz: theme.tick_hz,
            baked: Vec::new(),
            resolved: BTreeMap::new(),
        }
    }

    pub(crate) fn checkpoint(&self) -> BakerCheckpoint {
        BakerCheckpoint {
            baked_len: self.baked.len(),
            resolved: self.resolved.clone(),
        }
    }

    pub(crate) fn restore(&mut self, cp: BakerCheckpoint) {
        self.baked.truncate(cp.baked_len);
        self.resolved = cp.resolved;
    }

    pub(crate) fn timelines(&self) -> &[AnimTimeline] {
        &self.baked
    }

    pub(crate) fn known_animation_names(&self) -> impl Iterator<Item = &str> {
        self.animations.keys().map(String::as_str)
    }

    pub(crate) fn has_animation(&self, name: &str) -> bool {
        self.animations.contains_key(name)
    }

    pub(crate) fn ms_to_frames(&self, ms: f64) -> u32 {
        js_math_round((ms * f64::from(self.tick_hz)) / 1000.0).max(0.0) as u32
    }

    pub(crate) fn loop_to_frames(
        &self,
        loop_val: &KeyframeValue,
        where_ctx: &str,
    ) -> Result<u16, String> {
        let ms = match loop_val {
            KeyframeValue::Num(n) => Some(*n),
            KeyframeValue::Str(s) => parse_time(s.trim()),
        };
        let Some(ms) = ms.filter(|&m| m > 0.0) else {
            return Err(format!("{where_ctx}: bad loop period"));
        };
        let frames = self.ms_to_frames(ms);
        if !(1..=0xffff).contains(&frames) {
            return Err(format!("{where_ctx}: loop period out of range"));
        }
        Ok(frames as u16)
    }

    /// Resolve `animate-<name>`: returns `Ok(None)` if `name` is not in the theme,
    /// `Ok(Some(resolved))` on success, or `Err(msg)` on an unbakeable/malformed animation.
    pub(crate) fn resolve_animation(
        &mut self,
        name: &str,
    ) -> Result<Option<ResolvedAnimation>, String> {
        if let Some(memo) = self.resolved.get(name) {
            return Ok(memo.clone());
        }
        let Some(entry) = self.animations.get(name).cloned() else {
            self.resolved.insert(name.to_owned(), None);
            return Ok(None);
        };
        let where_ctx = format!("animation `{name}`");
        let (value_str, loop_opt) = match &entry {
            AnimationDef::Shorthand(s) => (s.as_str(), None),
            AnimationDef::WithLoop { value, loop_period } => (value.as_str(), loop_period.as_ref()),
        };

        let parts = split_top_level_commas(value_str);
        if parts.is_empty() {
            return Err(format!("{where_ctx}: empty animation value"));
        }
        if parts.len() > 0xff {
            return Err(format!("{where_ctx}: too many comma entries"));
        }
        let mut anim_ids = Vec::with_capacity(parts.len());
        for part in parts {
            let sh = self.parse_shorthand(part, &where_ctx)?;
            let timeline = self.bake_entry(&sh, &where_ctx)?;
            let id = self.intern_timeline(timeline)?;
            anim_ids.push(id);
        }
        let loop_frames = match loop_opt {
            Some(lp) => self.loop_to_frames(lp, &where_ctx)?,
            None => 0,
        };
        let result = ResolvedAnimation {
            anims: anim_ids,
            loop_frames,
        };
        self.resolved.insert(name.to_owned(), Some(result.clone()));
        Ok(Some(result))
    }

    fn intern_timeline(&mut self, tl: AnimTimeline) -> Result<u16, String> {
        if let Some(pos) = self.baked.iter().position(|existing| existing == &tl) {
            return Ok(pos as u16);
        }
        if self.baked.len() >= 0xffff {
            return Err("styles.bin: too many animations".to_owned());
        }
        let id = self.baked.len() as u16;
        self.baked.push(tl);
        Ok(id)
    }

    fn parse_shorthand(&self, entry: &str, where_ctx: &str) -> Result<ShorthandEntry, String> {
        let toks = tokenize_shorthand(entry);
        let mut name: Option<String> = None;
        let mut times: Vec<f64> = Vec::new();
        let mut easing: Option<EasingSpec> = None;
        let mut iterations: u16 = 1;
        let mut reverse = false;
        let mut fill: u8 = 0;

        for tok in toks {
            if let Some(t) = parse_time(tok) {
                times.push(t);
                continue;
            }
            if tok == "infinite" {
                iterations = 0;
                continue;
            }
            if !tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit()) {
                iterations = tok.parse::<u16>().map_err(|_| {
                    format!("{where_ctx}: iteration count `{tok}` out of u16 range")
                })?;
                continue;
            }
            if tok == "normal" || tok == "none" {
                continue;
            }
            if tok == "reverse" {
                reverse = true;
                continue;
            }
            if tok == "alternate" || tok == "alternate-reverse" {
                return Err(format!(
                    "{where_ctx}: `{tok}` is not supported — bake the mirrored keyframes explicitly."
                ));
            }
            if tok == "forwards" {
                fill |= ANIM_FILL_FORWARDS;
                continue;
            }
            if tok == "backwards" {
                fill |= ANIM_FILL_BACKWARDS;
                continue;
            }
            if tok == "both" {
                fill |= ANIM_FILL_FORWARDS | ANIM_FILL_BACKWARDS;
                continue;
            }
            if let Some(e) = parse_easing(tok) {
                easing = Some(e);
                continue;
            }
            if name.is_none() && self.keyframes.contains_key(tok) {
                name = Some(tok.to_owned());
                continue;
            }
            return Err(format!(
                "{where_ctx}: cannot parse `{tok}` in \"{entry}\" (unknown keyframes name or token)."
            ));
        }

        let Some(name) = name else {
            return Err(format!("{where_ctx}: no keyframes name in \"{entry}\"."));
        };
        if times.is_empty() {
            return Err(format!("{where_ctx}: \"{entry}\" needs a duration."));
        }
        if times.len() > 2 {
            return Err(format!(
                "{where_ctx}: \"{entry}\" has more than two time values."
            ));
        }
        Ok(ShorthandEntry {
            name,
            dur_ms: times[0],
            delay_ms: times.get(1).copied().unwrap_or(0.0),
            easing: easing.unwrap_or_else(css_default_ease),
            iterations,
            reverse,
            fill,
        })
    }

    fn bake_entry(&self, sh: &ShorthandEntry, where_ctx: &str) -> Result<AnimTimeline, String> {
        let frames = self
            .keyframes
            .get(&sh.name)
            .ok_or_else(|| format!("{where_ctx}: missing keyframes `{}`", sh.name))?;
        let mentions = decompose_keyframes(&sh.name, frames, &self.colors)?;
        if mentions.is_empty() {
            return Err(format!(
                "{where_ctx}: keyframes `{}` animate nothing.",
                sh.name
            ));
        }
        let period_frames_u32 = self.ms_to_frames(sh.dur_ms).max(1);
        if period_frames_u32 > 0xffff {
            return Err(format!("{where_ctx}: duration too long (max ~18 min)."));
        }
        let delay_frames_u32 = self.ms_to_frames(sh.delay_ms);
        if delay_frames_u32 > 0xffff {
            return Err(format!("{where_ctx}: delay too long."));
        }
        let period_frames = period_frames_u32 as u16;
        let delay_frames = delay_frames_u32 as u16;
        let easing = if sh.reverse {
            reverse_easing(sh.easing)
        } else {
            sh.easing
        };

        let mut tracks = Vec::with_capacity(mentions.len());
        for (prop_id, stops_map) in mentions {
            let mut stops: Vec<(f64, u32)> = stops_map.into_iter().map(|(k, v)| (k.0, v)).collect();
            stops.sort_by(|a, b| a.0.total_cmp(&b.0));
            if sh.reverse {
                stops = stops
                    .into_iter()
                    .map(|(pct, bits)| (100.0 - pct, bits))
                    .rev()
                    .collect();
            }
            let mut segments = Vec::new();
            for pair in stops.windows(2) {
                let t0 = js_math_round((pair[0].0 / 100.0) * f64::from(period_frames)) as u16;
                let t1 = js_math_round((pair[1].0 / 100.0) * f64::from(period_frames)) as u16;
                if t1 <= t0 {
                    continue;
                }
                segments.push(AnimSegment {
                    t0,
                    t1,
                    from: pair[0].1,
                    to: pair[1].1,
                    easing: easing.ordinal,
                    bezier: easing
                        .bezier
                        .map(|b| [b[0] as f32, b[1] as f32, b[2] as f32, b[3] as f32]),
                });
            }
            if segments.is_empty() {
                segments.push(AnimSegment {
                    t0: 0,
                    t1: period_frames,
                    from: stops[0].1,
                    to: stops[stops.len() - 1].1,
                    easing: Easing::Linear as u8,
                    bezier: None,
                });
            }
            tracks.push(AnimTrack {
                prop: prop_id,
                segments,
            });
        }

        Ok(AnimTimeline {
            delay_frames,
            period_frames,
            iterations: sh.iterations,
            fill: sh.fill,
            tracks,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct OrderedPct(f64);

impl PartialEq for OrderedPct {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}
impl Eq for OrderedPct {}
impl PartialOrd for OrderedPct {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrderedPct {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl OrderedPct {
    fn new(v: f64) -> Self {
        Self(if v == 0.0 { 0.0 } else { v })
    }
}

#[derive(Clone, Copy, Debug)]
struct EasingSpec {
    ordinal: u8,
    bezier: Option<[f64; 4]>,
}

fn css_default_ease() -> EasingSpec {
    EasingSpec {
        ordinal: Easing::CubicBezier as u8,
        bezier: Some([0.25, 0.1, 0.25, 1.0]),
    }
}

fn parse_easing(tok: &str) -> Option<EasingSpec> {
    match tok {
        "linear" => Some(EasingSpec {
            ordinal: Easing::Linear as u8,
            bezier: None,
        }),
        "ease" => Some(css_default_ease()),
        "ease-in" => Some(EasingSpec {
            ordinal: Easing::CubicBezier as u8,
            bezier: Some([0.42, 0.0, 1.0, 1.0]),
        }),
        "ease-out" => Some(EasingSpec {
            ordinal: Easing::CubicBezier as u8,
            bezier: Some([0.0, 0.0, 0.58, 1.0]),
        }),
        "ease-in-out" => Some(EasingSpec {
            ordinal: Easing::CubicBezier as u8,
            bezier: Some([0.42, 0.0, 0.58, 1.0]),
        }),
        _ => {
            let inner = tok.strip_prefix("cubic-bezier(")?.strip_suffix(')')?;
            let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
            if parts.len() != 4 {
                return None;
            }
            let x1 = parse_css_float(parts[0])?;
            let y1 = parse_css_float(parts[1])?;
            let x2 = parse_css_float(parts[2])?;
            let y2 = parse_css_float(parts[3])?;
            Some(EasingSpec {
                ordinal: Easing::CubicBezier as u8,
                bezier: Some([x1, y1, x2, y2]),
            })
        }
    }
}

fn reverse_easing(e: EasingSpec) -> EasingSpec {
    if let Some([x1, y1, x2, y2]) = e.bezier {
        EasingSpec {
            ordinal: e.ordinal,
            bezier: Some([1.0 - x2, 1.0 - y2, 1.0 - x1, 1.0 - y1]),
        }
    } else {
        e
    }
}

struct ShorthandEntry {
    name: String,
    dur_ms: f64,
    delay_ms: f64,
    easing: EasingSpec,
    iterations: u16,
    reverse: bool,
    fill: u8,
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b',' if depth == 0 => {
                let piece = s[start..i].trim();
                if !piece.is_empty() {
                    out.push(piece);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn tokenize_shorthand(entry: &str) -> Vec<&str> {
    let bytes = entry.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            if bytes[i] == b'(' {
                i += 1;
                while i < bytes.len() && bytes[i] != b')' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                break;
            }
            i += 1;
        }
        out.push(&entry[start..i]);
    }
    out
}

/// Parse CSS number matching `/^-?\d*\.?\d+$/`.
fn parse_css_float(s: &str) -> Option<f64> {
    let rest = s.strip_prefix('-').unwrap_or(s);
    if rest.is_empty() {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut i = 0;
    let mut digits = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let mut frac_digits = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            frac_digits += 1;
        }
        if frac_digits == 0 {
            return None;
        }
        digits += frac_digits;
    }
    if digits == 0 || i != bytes.len() {
        return None;
    }
    let v: f64 = s.parse().ok()?;
    v.is_finite().then_some(v)
}

/// `0.6s` | `250ms` | `.5s` -> ms.
pub(crate) fn parse_time(tok: &str) -> Option<f64> {
    if let Some(num) = tok.strip_suffix("ms") {
        parse_css_float(num)
    } else if let Some(num) = tok.strip_suffix('s') {
        parse_css_float(num).map(|v| v * 1000.0)
    } else {
        None
    }
}

fn reject_unbakeable(v: &str, where_ctx: &str) -> Result<(), String> {
    if v.contains("calc(") || v.contains("var(") {
        return Err(format!(
            "{where_ctx}: `{v}` — calc()/var() is not build-time bakeable; write the resolved value."
        ));
    }
    if v.contains('%') {
        return Err(format!(
            "{where_ctx}: `{v}` — percentages are not bakeable (the core has no reference box at runtime); write px."
        ));
    }
    Ok(())
}

fn parse_kf_px(val: &KeyframeValue, where_ctx: &str) -> Result<f64, String> {
    match val {
        KeyframeValue::Num(n) => Ok(*n),
        KeyframeValue::Str(s) => {
            let v = s.trim();
            reject_unbakeable(v, where_ctx)?;
            let num_part = v.strip_suffix("px").unwrap_or(v);
            parse_css_float(num_part)
                .ok_or_else(|| format!("{where_ctx}: `{s}` is not a px value."))
        }
    }
}

fn parse_kf_scalar(val: &KeyframeValue, where_ctx: &str) -> Result<f64, String> {
    match val {
        KeyframeValue::Num(n) => Ok(*n),
        KeyframeValue::Str(s) => {
            let v = s.trim();
            reject_unbakeable(v, where_ctx)?;
            parse_css_float(v).ok_or_else(|| format!("{where_ctx}: `{s}` is not a number."))
        }
    }
}

fn parse_kf_deg(val: &KeyframeValue, where_ctx: &str) -> Result<f64, String> {
    match val {
        KeyframeValue::Num(n) => Ok(*n),
        KeyframeValue::Str(s) => {
            let v = s.trim();
            reject_unbakeable(v, where_ctx)?;
            let num_part = v.strip_suffix("deg").unwrap_or(v);
            parse_css_float(num_part)
                .ok_or_else(|| format!("{where_ctx}: `{s}` is not a degree value."))
        }
    }
}

fn parse_kf_color(
    val: &KeyframeValue,
    where_ctx: &str,
    theme_colors: &BTreeMap<String, u32>,
) -> Result<u32, String> {
    let KeyframeValue::Str(s) = val else {
        return Err(format!("{where_ctx}: colors must be strings."));
    };
    let v = s.trim();
    if let Some(h) = v.strip_prefix('#')
        && matches!(h.len(), 3 | 6 | 8)
        && let Some(c) = parse_hex_color(v)
    {
        return Ok(c);
    }
    if let Some(c) = theme_colors
        .get(v)
        .copied()
        .or_else(|| palette_color(v))
        .or_else(|| parse_rgb_fn_color(v))
    {
        return Ok(c);
    }
    if v == "transparent" {
        return Ok(abgr(0, 0, 0, 0));
    }
    Err(format!("{where_ctx}: unknown color `{s}`."))
}

#[derive(Clone, Copy)]
enum KfEncodeKind {
    Px,
    Scalar,
    Deg,
    Color,
}

fn keyframe_prop_spec(camel_name: &str) -> Option<(&'static [u8], KfEncodeKind)> {
    use KfEncodeKind::{Color, Deg, Px, Scalar};
    const PADDING_ALL: &[u8] = &[
        prop::PADDING_T,
        prop::PADDING_R,
        prop::PADDING_B,
        prop::PADDING_L,
    ];
    const MARGIN_ALL: &[u8] = &[
        prop::MARGIN_T,
        prop::MARGIN_R,
        prop::MARGIN_B,
        prop::MARGIN_L,
    ];
    const INSET_ALL: &[u8] = &[prop::INSET_T, prop::INSET_R, prop::INSET_B, prop::INSET_L];

    match camel_name {
        "opacity" => Some((&[prop::OPACITY], Scalar)),
        "width" => Some((&[prop::WIDTH], Px)),
        "height" => Some((&[prop::HEIGHT], Px)),
        "top" => Some((&[prop::INSET_T], Px)),
        "right" => Some((&[prop::INSET_R], Px)),
        "bottom" => Some((&[prop::INSET_B], Px)),
        "left" => Some((&[prop::INSET_L], Px)),
        "inset" => Some((INSET_ALL, Px)),
        "borderRadius" => Some((&[prop::RADIUS], Px)),
        "backgroundColor" => Some((&[prop::BG_COLOR], Color)),
        "color" => Some((&[prop::TEXT_COLOR], Color)),
        "borderColor" => Some((&[prop::BORDER_COLOR], Color)),
        "borderWidth" => Some((&[prop::BORDER_WIDTH], Px)),
        "letterSpacing" => Some((&[prop::TRACKING], Px)),
        "lineHeight" => Some((&[prop::LINE_HEIGHT], Px)),
        "gap" => Some((&[prop::GAP], Px)),
        "padding" => Some((PADDING_ALL, Px)),
        "margin" => Some((MARGIN_ALL, Px)),
        "translateX" => Some((&[prop::TRANSLATE_X], Px)),
        "translateY" => Some((&[prop::TRANSLATE_Y], Px)),
        "rotate" => Some((&[prop::ROTATE], Deg)),
        "scale" => Some((&[prop::SCALE], Scalar)),
        "scaleX" => Some((&[prop::SCALE_X], Scalar)),
        "scaleY" => Some((&[prop::SCALE_Y], Scalar)),
        "rotateX" => Some((&[prop::ROTATE_X], Deg)),
        "rotateY" => Some((&[prop::ROTATE_Y], Deg)),
        "translateZ" => Some((&[prop::TRANSLATE_Z], Px)),
        "arcStart" => Some((&[prop::ARC_START], Deg)),
        "arcSweep" => Some((&[prop::ARC_SWEEP], Deg)),
        "arcWidth" => Some((&[prop::ARC_WIDTH], Px)),
        "skewX" => Some((&[prop::SKEW_X], Deg)),
        _ => None,
    }
}

fn kebab_to_camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper_next = false;
    for ch in name.chars() {
        if ch == '-' {
            upper_next = true;
        } else if upper_next && ch.is_ascii_lowercase() {
            out.push(ch.to_ascii_uppercase());
            upper_next = false;
        } else {
            if upper_next {
                out.push('-');
                upper_next = false;
            }
            out.push(ch);
        }
    }
    if upper_next {
        out.push('-');
    }
    out
}

fn transform_identity(prop_id: u8) -> f64 {
    match prop_id {
        prop::SCALE_X | prop::SCALE_Y => 1.0,
        _ => 0.0,
    }
}

fn parse_transform_string(
    val: &KeyframeValue,
    where_ctx: &str,
) -> Result<BTreeMap<u8, f64>, String> {
    let KeyframeValue::Str(s) = val else {
        return Err(format!("{where_ctx}: transform must be a string."));
    };
    reject_unbakeable(s, where_ctx)?;
    let mut out = BTreeMap::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut matched = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let fn_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let fn_name = &s[fn_start..i];
        if i >= bytes.len() || bytes[i] != b'(' {
            continue;
        }
        i += 1;
        let args_start = i;
        while i < bytes.len() && bytes[i] != b')' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let args_raw = &s[args_start..i];
        i += 1;
        matched += 1;

        let args: Vec<&str> = args_raw.split(',').map(str::trim).collect();
        let w = format!("{where_ctx} transform {fn_name}()");
        let arg_val = |idx: usize| KeyframeValue::Str(args[idx].to_owned());

        match fn_name {
            "translate" => {
                out.insert(prop::TRANSLATE_X, parse_kf_px(&arg_val(0), &w)?);
                let ty = if args.len() > 1 {
                    parse_kf_px(&arg_val(1), &w)?
                } else {
                    0.0
                };
                out.insert(prop::TRANSLATE_Y, ty);
            }
            "translateX" => {
                out.insert(prop::TRANSLATE_X, parse_kf_px(&arg_val(0), &w)?);
            }
            "translateY" => {
                out.insert(prop::TRANSLATE_Y, parse_kf_px(&arg_val(0), &w)?);
            }
            "translateZ" => {
                out.insert(prop::TRANSLATE_Z, parse_kf_px(&arg_val(0), &w)?);
            }
            "rotate" => {
                out.insert(prop::ROTATE, parse_kf_deg(&arg_val(0), &w)?);
            }
            "rotateX" => {
                out.insert(prop::ROTATE_X, parse_kf_deg(&arg_val(0), &w)?);
            }
            "rotateY" => {
                out.insert(prop::ROTATE_Y, parse_kf_deg(&arg_val(0), &w)?);
            }
            "skewX" => {
                out.insert(prop::SKEW_X, parse_kf_deg(&arg_val(0), &w)?);
            }
            "perspective" => {}
            "scale" => {
                let sx = parse_kf_scalar(&arg_val(0), &w)?;
                let sy = if args.len() > 1 {
                    parse_kf_scalar(&arg_val(1), &w)?
                } else {
                    sx
                };
                out.insert(prop::SCALE_X, sx);
                out.insert(prop::SCALE_Y, sy);
            }
            "scaleX" => {
                out.insert(prop::SCALE_X, parse_kf_scalar(&arg_val(0), &w)?);
            }
            "scaleY" => {
                out.insert(prop::SCALE_Y, parse_kf_scalar(&arg_val(0), &w)?);
            }
            _ => return Err(format!("{w}: unsupported transform function.")),
        }
    }

    if matched == 0 && s.trim() != "none" {
        return Err(format!("{where_ctx}: cannot parse transform `{s}`."));
    }
    Ok(out)
}

fn parse_pct(sel: &str, where_ctx: &str) -> Result<f64, String> {
    if sel == "from" {
        return Ok(0.0);
    }
    if sel == "to" {
        return Ok(100.0);
    }
    let Some(num_str) = sel.strip_suffix('%') else {
        return Err(format!("{where_ctx}: bad keyframe selector `{sel}`."));
    };
    if num_str.starts_with('-') {
        return Err(format!("{where_ctx}: bad keyframe selector `{sel}`."));
    }
    let Some(p) = parse_css_float(num_str) else {
        return Err(format!("{where_ctx}: bad keyframe selector `{sel}`."));
    };
    if !(0.0..=100.0).contains(&p) {
        return Err(format!(
            "{where_ctx}: keyframe selector `{sel}` out of range."
        ));
    }
    Ok(p)
}

fn decompose_keyframes(
    name: &str,
    frames: &Keyframes,
    theme_colors: &BTreeMap<String, u32>,
) -> Result<BTreeMap<u8, BTreeMap<OrderedPct, u32>>, String> {
    let where_ctx = format!("keyframes `{name}`");
    let mut mentions: BTreeMap<u8, BTreeMap<OrderedPct, u32>> = BTreeMap::new();
    let mut transform_pcts: Vec<(f64, BTreeMap<u8, f64>)> = Vec::new();
    let mut transform_union: BTreeSet<u8> = BTreeSet::new();

    for (sel, props) in frames {
        let mut pcts = Vec::new();
        for part in sel.split(',') {
            pcts.push(parse_pct(part.trim(), &where_ctx)?);
        }
        for pct in pcts {
            for (raw_key, val) in props {
                let key = kebab_to_camel(raw_key);
                if key == "transform" {
                    let decomposed = parse_transform_string(val, &where_ctx)?;
                    for &p in decomposed.keys() {
                        transform_union.insert(p);
                    }
                    transform_pcts.push((pct, decomposed));
                    continue;
                }
                let Some((prop_ids, enc_kind)) = keyframe_prop_spec(&key) else {
                    return Err(format!("{where_ctx}: unsupported property `{raw_key}`."));
                };
                let prop_where = format!("{where_ctx} {raw_key}");
                let bits = match enc_kind {
                    KfEncodeKind::Px => f32_bits_f64(parse_kf_px(val, &prop_where)?),
                    KfEncodeKind::Scalar => f32_bits_f64(parse_kf_scalar(val, &prop_where)?),
                    KfEncodeKind::Deg => f32_bits_f64(parse_kf_deg(val, &prop_where)?),
                    KfEncodeKind::Color => parse_kf_color(val, &prop_where, theme_colors)?,
                };
                for &p in prop_ids {
                    mentions
                        .entry(p)
                        .or_default()
                        .insert(OrderedPct::new(pct), bits);
                }
            }
        }
    }

    for (pct, decomposed) in transform_pcts {
        for &p in &transform_union {
            let v = decomposed
                .get(&p)
                .copied()
                .unwrap_or_else(|| transform_identity(p));
            mentions
                .entry(p)
                .or_default()
                .insert(OrderedPct::new(pct), f32_bits_f64(v));
        }
    }

    for (&prop_id, stops) in &mentions {
        if !is_animatable(prop_id) {
            return Err(format!("{where_ctx}: prop id {prop_id} is not animatable."));
        }
        let first = stops.keys().next().map(|k| k.0);
        let last = stops.keys().next_back().map(|k| k.0);
        if first != Some(0.0) || last != Some(100.0) {
            return Err(format!(
                "{where_ctx}: a property must be pinned at BOTH from/0% and to/100% \
                 (CSS falls back to the computed style there, which is not bakeable)."
            ));
        }
    }

    Ok(mentions)
}
